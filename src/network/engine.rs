//! Background preparation and a memory-only frame-to-packet path.

use std::{
    cell::OnceCell,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::json;
use solana_keypair::{Keypair, read_keypair_file};
use solana_message::AddressLookupTableAccount;
use solana_signature::Signature;
use solana_signer::Signer;
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::MissedTickBehavior,
};

use crate::{
    config::Settings,
    dex::{self, DexKind},
    router::{
        compute::{CPI_LIMIT_THREE, CPI_LIMIT_TWO},
        graph::{Route, USDC, USDT},
        optimizer::{Candidate, Evaluation, Optimizer},
    },
    state::{Account, AccountVersion, Bank, BlockhashState, Pubkey, StateStore},
    tx::{
        builder,
        hot_path::{self, MarketFrame, QuoteAdmission, SigningContext},
        tracker::{self, Tracker},
    },
};

use super::{
    NetworkError,
    bridge_filter::{BridgeFilter, BridgeLane},
    indexer::{self, CLOCK, IndexSnapshot},
    laserstream::{self, SlotStatus, StreamEvent, StreamMetrics},
    maintenance::{self, SetupSnapshot},
    observe::{Plans, apply_pool_header_with_bitmap, plans, rolling_bitmap_pool, watched},
    post_quote_snapshot::{PostQuoteArchive, PostQuoteArchiveError, PostQuoteSnapshot},
    probe_wallet,
    rpc::{ACCOUNT_BATCH_LIMIT, Rpc, TradePermit},
    sender::{
        DualSendReceipt, PostWindow, SendReceipt, SenderError,
        try_start_triton_pair,
    },
    shreds::{
        observer::ShredTrigger,
        speculative_state::{
            SpeculationError, SpeculativeQuote, TxPosition, filter_watched_transaction,
        },
    },
    stream_bank::{
        AdaptiveOraclePair, FramePoint, StreamBank, StreamBankError, check_provisional_amm_vaults,
    },
    stream_warmup::{self, WarmSnapshot},
};

mod shred_hybrid;
use shred_hybrid::{PendingShred, ShredHybrid};

type AnyError = Box<dyn std::error::Error + Send + Sync>;
type PoolSet = Vec<Pubkey>;
const MAX_FRAME_AGE: Duration = Duration::from_millis(400);
const MAX_SETTLEMENT_DRAIN: Duration = Duration::from_secs(30);
const POST_QUOTE_ARCHIVE_CAPACITY: usize = 8;
const MAX_BUFFERED_SLOTS: u64 = 4;
const CLAIM_HISTORY_SLOTS: u64 = 512;
const MAX_STREAM_RECOVERIES_WITHOUT_PROGRESS: usize = 5;
const MAX_BOOTSTRAP_PASSES: usize = 8;
const HASH_REFRESH_GRACE: Duration = Duration::from_millis(750);
const PROBE_WSOL: u64 = 150_000_000;
const PROBE_STREAM_BYTES: u64 = 600_000_000;
const SHRED_TRIGGER_CAPACITY: usize = 256;
const MAX_SHRED_ROUTES_PER_POOL: usize = 25;

#[derive(Clone, Copy)]
struct WalletScope {
    payer: Pubkey,
    alt: Pubkey,
    additional_alts: [Option<Pubkey>; builder::MAX_LOOKUP_TABLES - 1],
    probe: bool,
}

impl WalletScope {
    fn lookup_addresses(self) -> impl Iterator<Item = Pubkey> {
        std::iter::once(self.alt).chain(self.additional_alts.into_iter().flatten())
    }
}

#[derive(Default, serde::Serialize)]
struct RouteStats {
    evaluated: u64,
    spot_rejected: u64,
    quote_unavailable: u64,
    fee_rejected: u64,
    gross_rejected: u64,
    gross_above_cap: u64,
    provisional_positive: u64,
    provisional_parent_unproven: u64,
    provisional_signed: u64,
    provisional_vault_blocked: u64,
    oracle_snapshot_groups_blocked: u64,
    provisional_bridge_filtered: u64,
    settled_bridge_filtered: u64,
    settled_evaluated: u64,
    positive: u64,
    strategy_rejected: u64,
    duplicate_target_rejected: u64,
    signed: u64,
    build_rejected: u64,
}

#[derive(Default, serde::Serialize)]
struct ProbeStats {
    market_frames: u64,
    clock_frames: u64,
    clock_slot_mismatch_updates: u64,
    processed_slots: u64,
    frames_deferred_for_clock: u64,
    frames_without_clock: u64,
    groups_without_stream_snapshot: u64,
    settled_groups_without_stream_snapshot: u64,
    stream_snapshot_rejections: BTreeMap<&'static str, u64>,
    settled_snapshot_rejections: BTreeMap<&'static str, u64>,
    quote_frame_rejected: u64,
    settled_frame_expired: u64,
    funding_blocked: u64,
    transit_lock_blocked: u64,
    nonempty_transit_blocked: u64,
    market_batch: MarketBatchStats,
    timing: EngineTiming,
    shreds: ShredQuoteStats,
    two_pool: RouteStats,
    three_pool: RouteStats,
}

#[derive(Default, serde::Serialize)]
struct ShredQuoteStats {
    triggers: u64,
    trigger_queue: DurationStats,
    admitted_trigger_queue: DurationStats,
    frame_to_quote: DurationStats,
    route_quote_compute: DurationStats,
    stale: u64,
    stale_on_dequeue: u64,
    slot_rejected: u64,
    fork_rejected: u64,
    same_slot_unproved: u64,
    same_slot_no_pool_signature: u64,
    same_slot_observed: u64,
    same_slot_fallback_no_parent: u64,
    same_slot_fallback_attempted: u64,
    same_slot_fallback_projected: u64,
    snapshot_rejected: u64,
    snapshot_rejections: BTreeMap<&'static str, u64>,
    oracle_snapshot_groups_blocked: u64,
    account_resolution_rejected: u64,
    missing_accounts: u64,
    projection_attempts: u64,
    projection_rejected: u64,
    projection_rejections: BTreeMap<&'static str, u64>,
    projected: u64,
    projected_groups: u64,
    shared_route_banks: u64,
    evaluated: u64,
    spot_rejected: u64,
    quote_unavailable: u64,
    gross_rejected: u64,
    gross_above_cap: u64,
    fee_rejected: u64,
    positive: u64,
    unwatched_quote_rows: u64,
    signed: u64,
    hybrid_pending: u64,
    hybrid_pending_full: u64,
    hybrid_expired: u64,
    hybrid_confirmed_groups: u64,
    hybrid_requoted: u64,
    hybrid_positive: u64,
    hybrid_requote_spot_rejected: u64,
    hybrid_requote_quote_unavailable: u64,
    hybrid_requote_gross_rejected: u64,
    hybrid_requote_gross_above_cap: u64,
    hybrid_requote_fee_rejected: u64,
    hybrid_snapshot_rejections: BTreeMap<&'static str, u64>,
    hybrid_quote_compute: DurationStats,
    hybrid_frame_to_quote: DurationStats,
}

#[derive(Default, serde::Serialize)]
struct MarketBatchStats {
    events: u64,
    batches: u64,
    max_events: u64,
    stale_on_dequeue: u64,
    stale_before_grouping: u64,
    coalesced_account_updates: u64,
    coalesced_provisional_groups: u64,
    coalesced_settled_groups: u64,
    early_provisional_groups: u64,
    early_settled_groups: u64,
    early_age: DurationStats,
    early_queue: DurationStats,
    provisional_wait_after_dequeue: DurationStats,
}

impl MarketBatchStats {
    fn skip_stale(
        &mut self,
        update: &MarketUpdate,
        source: QuoteSource,
        now: Instant,
        max_age: Duration,
    ) -> bool {
        let age = now.saturating_duration_since(update.market_received_at);
        if age <= max_age {
            return false;
        }
        match source {
            QuoteSource::Provisional => self.early_provisional_groups += 1,
            QuoteSource::Settled => self.early_settled_groups += 1,
            QuoteSource::Shredstream => unreachable!("UDP age is tracked separately"),
        }
        self.early_age.record(age);
        self.early_queue.record(
            update
                .dequeued_at
                .saturating_duration_since(update.market_received_at),
        );
        true
    }

    fn retain_fresh_updates(&mut self, updates: &mut SlotUpdates, now: Instant, max_age: Duration) {
        let before = updates.len();
        updates.retain(|_, update| {
            now.saturating_duration_since(update.market_received_at) <= max_age
        });
        self.stale_before_grouping += (before - updates.len()) as u64;
    }
}

#[derive(Default, serde::Serialize)]
struct DurationStats {
    count: u64,
    sum_us: u128,
    max_us: u128,
}

impl DurationStats {
    fn record(&mut self, duration: Duration) {
        let micros = duration.as_micros();
        self.count += 1;
        self.sum_us += micros;
        self.max_us = self.max_us.max(micros);
    }
}

#[derive(Default, serde::Serialize)]
struct EngineTiming {
    market_queue: DurationStats,
    admitted_market_queue: DurationStats,
    grpc_provisional_frame_to_quote: DurationStats,
    grpc_settled_frame_to_quote: DurationStats,
    provisional_dispatch: DurationStats,
    processed_queue: DurationStats,
    frame_to_processed: DurationStats,
    settled_ranking: DurationStats,
}

#[derive(Default, serde::Serialize)]
struct MarketRpcStats {
    interval_ms: u64,
    bootstraps: u64,
    bootstrap_requests: u64,
    bootstrap_keys: usize,
    bootstrap_nulls: usize,
    page_requests: u64,
    page_rpc_errors: u64,
    pages_read: u64,
    page_nulls: u64,
    verification_requests: u64,
    verification_errors: u64,
    verification_compared: u64,
    verification_mismatches: u64,
}

impl ProbeStats {
    fn route(&mut self, length: usize) -> &mut RouteStats {
        if length == 2 {
            &mut self.two_pool
        } else {
            &mut self.three_pool
        }
    }
}

struct MarketWork {
    pools: PoolSet,
    routes: Vec<Route>,
    watch: Vec<Pubkey>,
    market_watch: Vec<Pubkey>,
    rolling_pages: Vec<Pubkey>,
    adaptive_oracles: Vec<AdaptiveOraclePair>,
    exclusive_updates: HashMap<Pubkey, Option<Pubkey>>,
}

impl MarketWork {
    fn oracle_snapshot_blocked(&self, bank: &Bank, source: QuoteSource, counter: &mut u64) -> bool {
        let Some(pair) = self
            .adaptive_oracles
            .iter()
            .find(|pair| !pair.coherent(bank))
        else {
            return false;
        };
        *counter += 1;
        if *counter <= 8 {
            json_log(json!({
                "stage": "ORCA_ORACLE_SNAPSHOT_BLOCKED", "quote_source": source,
                "slot": bank.slot(), "pool": pair.pool.to_string(), "oracle": pair.oracle.to_string(),
                "pool_slot": bank.account_observed_slot(&pair.pool),
                "oracle_slot": bank.account_observed_slot(&pair.oracle),
                "pool_write_version": bank.account_observed_write_version(&pair.pool),
                "oracle_write_version": bank.account_observed_write_version(&pair.oracle),
            }));
        }
        true
    }
}

struct ReadyBank {
    work: Arc<MarketWork>,
    bank: Arc<Bank>,
    required_accounts: BTreeSet<Pubkey>,
    lookup: Vec<AddressLookupTableAccount>,
    native_balance: u64,
    wsol_balance: u64,
}

type RoutesByAccount = HashMap<Pubkey, Vec<Arc<MarketWork>>>;

struct ShredPoolWork {
    work: Arc<MarketWork>,
    routes: Vec<Route>,
}

type ShredRoutesByPool = HashMap<Pubkey, Vec<ShredPoolWork>>;

struct ShredRouteIndex {
    by_pool: ShredRoutesByPool,
    protected_market: Vec<Pubkey>,
}

impl ShredRouteIndex {
    fn new(index: &IndexSnapshot, plans: &Plans, work: &[Arc<MarketWork>]) -> Self {
        Self {
            by_pool: shred_routes_by_pool(work, |pool| {
                index
                    .pools
                    .get(pool)
                    .map(|row| row.entry.sol_depth_lamports)
            }),
            protected_market: plans
                .values()
                .flat_map(|plan| plan.1.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }
}
type GroupsInSlot = BTreeMap<PoolSet, PendingGroup>;
type FrameGroups = BTreeMap<u64, GroupsInSlot>;
type SlotUpdates = BTreeMap<Pubkey, MarketUpdate>;

#[derive(Clone)]
struct MarketUpdate {
    event: Arc<StreamEvent>,
    dequeued_at: Instant,
    market_received_at: Instant,
    first_route_event_at: Instant,
}

impl MarketUpdate {
    fn new(event: StreamEvent, dequeued_at: Instant, market_received_at: Instant) -> Self {
        Self {
            event: Arc::new(event),
            dequeued_at,
            market_received_at,
            first_route_event_at: market_received_at,
        }
    }

    fn frame(&self) -> Option<MarketFrame<'_>> {
        let mut frame = MarketFrame::from_stream(&self.event)?;
        // Account provenance can be enriched after the original bytes arrived.
        frame.received_at = self.market_received_at;
        Some(frame)
    }

    fn trigger_order(&self) -> (u64, Instant, u64) {
        let MarketFrame {
            slot,
            received_at,
            write_version,
            ..
        } = self
            .frame()
            .expect("a queued quote trigger has account bytes");
        (slot, received_at, write_version)
    }

    fn coalesced_span(&self) -> Duration {
        self.market_received_at
            .saturating_duration_since(self.first_route_event_at)
    }
}

fn queue_latest_account(
    updates: &mut SlotUpdates,
    address: Pubkey,
    mut update: MarketUpdate,
) -> bool {
    if let Some(previous) = updates.get(&address) {
        update.first_route_event_at = update
            .first_route_event_at
            .min(previous.first_route_event_at);
    }
    updates.insert(address, update).is_some()
}

#[derive(Clone)]
struct PendingGroup {
    work: Arc<MarketWork>,
    update: MarketUpdate,
    exclusive_trigger: Option<Pubkey>,
}

fn merge_group(groups: &mut GroupsInSlot, mut next: PendingGroup) -> bool {
    use std::collections::btree_map::Entry;
    match groups.entry(next.work.pools.clone()) {
        Entry::Vacant(entry) => {
            entry.insert(next);
            false
        }
        Entry::Occupied(mut entry) => {
            let previous = entry.get_mut();
            let previous_order = previous.update.trigger_order();
            let next_order = next.update.trigger_order();
            if previous_order.0 == next_order.0 {
                let common = common_trigger(previous.exclusive_trigger, next.exclusive_trigger);
                let first = previous
                    .update
                    .first_route_event_at
                    .min(next.update.first_route_event_at);
                next.update.first_route_event_at = first;
                previous.update.first_route_event_at = first;
                next.exclusive_trigger = common;
                previous.exclusive_trigger = common;
            }
            if next_order >= previous_order {
                *previous = next;
            }
            true
        }
    }
}

fn collect_groups(updates: SlotUpdates, routes: &RoutesByAccount) -> (GroupsInSlot, u64) {
    let mut groups = GroupsInSlot::new();
    let mut coalesced = 0;
    for (address, update) in updates {
        if update.frame().is_none() {
            continue;
        }
        for work in routes.get(&address).into_iter().flatten() {
            let exclusive_trigger = work.exclusive_updates.get(&address).copied().flatten();
            coalesced += u64::from(merge_group(
                &mut groups,
                PendingGroup {
                    work: work.clone(),
                    update: update.clone(),
                    exclusive_trigger,
                },
            ));
        }
    }
    (groups, coalesced)
}

fn common_trigger(previous: Option<Pubkey>, next: Option<Pubkey>) -> Option<Pubkey> {
    previous.filter(|pool| Some(*pool) == next)
}

struct EvaluatedGroup {
    work: Arc<MarketWork>,
    trigger: QuoteTrigger,
    bank: Option<Arc<Bank>>,
    ready: Option<ReadyBank>,
    timing: PacketTiming,
    source: QuoteSource,
}

enum QuoteTrigger {
    Grpc(MarketUpdate),
    Shred {
        identity: ShredIdentity,
        address: Pubkey,
        account: Account,
        base_write_version: u64,
        received_at: Instant,
        effect_keys: Vec<Pubkey>,
    },
}

#[derive(Clone, Copy)]
struct ShredIdentity {
    slot: u64,
    base_slot: u64,
    signature: Signature,
    bank_state: &'static str,
}

impl QuoteTrigger {
    fn frame(&self) -> Option<MarketFrame<'_>> {
        match self {
            Self::Grpc(update) => update.frame(),
            Self::Shred {
                identity,
                address,
                account,
                base_write_version,
                received_at,
                ..
            } => Some(MarketFrame::from_projection(
                *address,
                identity.base_slot,
                *base_write_version,
                account,
                *received_at,
            )),
        }
    }

    fn first_route_event_at(&self) -> Instant {
        match self {
            Self::Grpc(update) => update.first_route_event_at,
            Self::Shred { received_at, .. } => *received_at,
        }
    }

    fn shred_identity(&self) -> Option<ShredIdentity> {
        match self {
            Self::Grpc(_) => None,
            Self::Shred { identity, .. } => Some(*identity),
        }
    }

    fn shred_effect_keys(&self) -> &[Pubkey] {
        match self {
            Self::Grpc(_) => &[],
            Self::Shred { effect_keys, .. } => effect_keys,
        }
    }
}

struct RankedCandidate {
    group: usize,
    target: Pubkey,
    candidate: Candidate,
}

impl RankedCandidate {
    fn new(group: usize, candidate: Candidate) -> Self {
        Self {
            group,
            target: route_target(candidate.route),
            candidate,
        }
    }
}

fn route_target(route: Route) -> Pubkey {
    let stable = |mint| matches!(mint, USDC | USDT);
    match route {
        Route::Two([first, _]) => first.mint_out,
        Route::Three([first, middle, _]) => {
            let (a, b) = (first.mint_out, middle.mint_out);
            match (stable(a), stable(b)) {
                (true, false) => b,
                (false, true) => a,
                // Stable-only triangles still need the same key in both directions.
                _ => a.max(b),
            }
        }
    }
}

#[derive(Default)]
struct SlotClaims {
    watermark: u64,
    targets: BTreeMap<u64, BTreeSet<Pubkey>>,
}

impl SlotClaims {
    fn advance(&mut self, slot: u64) {
        if slot > self.watermark {
            self.watermark = slot;
            let floor = slot.saturating_sub(CLAIM_HISTORY_SLOTS);
            if self
                .targets
                .first_key_value()
                .is_some_and(|(&oldest, _)| oldest < floor)
            {
                self.targets = self.targets.split_off(&floor);
            }
        }
    }

    fn available(&self, slot: u64, target: Pubkey) -> bool {
        slot >= self.watermark.saturating_sub(CLAIM_HISTORY_SLOTS)
            && self
                .targets
                .get(&slot)
                .is_none_or(|targets| !targets.contains(&target))
    }

    fn claim(&mut self, slot: u64, target: Pubkey) {
        debug_assert!(self.available(slot, target));
        self.targets.entry(slot).or_default().insert(target);
    }
}

#[derive(Clone, Copy, serde::Serialize)]
struct PacketTiming {
    frame_queue_us: u128,
    coalesced_first_to_last_us: u128,
    frame_to_processed_us: Option<u128>,
    processed_queue_us: Option<u128>,
    settled_group_eval_us: Option<u128>,
    provisional_group_eval_us: Option<u128>,
    shred_group_eval_us: Option<u128>,
    processed_to_ranked_us: Option<u128>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum QuoteSource {
    Provisional,
    Settled,
    Shredstream,
}

impl QuoteSource {
    fn uses_triton_rpc(self, enabled: bool) -> bool {
        match self {
            Self::Provisional | Self::Settled | Self::Shredstream => enabled,
        }
    }
}

#[derive(Default)]
struct NewPage {
    coverage_floor: Option<u64>,
    retry_at_finalized: u64,
}

struct ClosedSlot {
    slot: u64,
    received_at: Instant,
    dequeued_at: Instant,
    groups: GroupsInSlot,
}

#[derive(Default)]
struct MarketDispatch {
    ready: BTreeMap<u64, SlotUpdates>,
    closed: Vec<ClosedSlot>,
    hybrid_changed: BTreeSet<Pubkey>,
    hybrid_proof_changed: bool,
}

impl MarketDispatch {
    fn queue(&mut self, slot: u64, address: Pubkey, update: MarketUpdate) -> bool {
        queue_latest_account(self.ready.entry(slot).or_default(), address, update)
    }
}

enum Action {
    None,
    Market(MarketDispatch),
    Shreds(Vec<(ShredTrigger, Duration)>),
    Rebootstrap(&'static str),
}

enum MarketRead {
    Pages(u64, Vec<Pubkey>, Result<WarmSnapshot, NetworkError>),
    Verify(u64, Result<WarmSnapshot, NetworkError>),
}

#[derive(Clone, Copy, serde::Serialize)]
struct WalletSample {
    slot: u64,
    sol_lamports: u64,
    wsol_lamports: Option<u64>,
}

async fn wallet_summary(rpc: &Rpc, payer: Pubkey) -> Result<WalletSample, AnyError> {
    let ata =
        maintenance::canonical_ata(payer, maintenance::WSOL_MINT, maintenance::CLASSIC_TOKEN)?;
    let addresses = [payer, ata];
    let row = rpc.get_multiple_accounts(&addresses, None).await?;
    let snapshot = SetupSnapshot::from_rpc(row.slot, &addresses, row.rows)?;
    let status = maintenance::payer_status(&snapshot, payer)?;
    Ok(WalletSample {
        slot: row.slot,
        sol_lamports: status.native_lamports,
        wsol_lamports: status.wsol.balance,
    })
}

fn market_work(
    index: &IndexSnapshot,
    wallet: WalletScope,
    plans: &super::observe::Plans,
    stablecoin_bridges_only: bool,
) -> Vec<Arc<MarketWork>> {
    let base_plans: HashMap<_, _> = index
        .pools
        .iter()
        .filter(|(_, indexed)| indexed.plan.has_rolling_arrays())
        .filter_map(|(&pool, indexed)| {
            let base = indexer::execution_pool_plan(&indexed.bank, pool).ok()?;
            Some((pool, base.watch))
        })
        .collect();
    let mut groups = BTreeMap::<PoolSet, Vec<Route>>::new();
    for pool in index.pools.keys() {
        for &route in index
            .graph
            .execution_routes_for_update(pool, stablecoin_bridges_only)
        {
            let mut keys: Vec<_> = route.legs().iter().map(|leg| leg.pool).collect();
            keys.sort_unstable();
            let routes = groups.entry(keys).or_default();
            if !routes.contains(&route) {
                routes.push(route);
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|(pools, routes)| {
            let mut market = BTreeSet::new();
            let mut rolling_pages = BTreeSet::new();
            let mut exclusive_updates = HashMap::new();
            let mut discovery = HashMap::new();
            let mut adaptive_oracles = Vec::new();
            for pool in &pools {
                let indexed = index.pools.get(pool)?;
                let keys = &plans.get(pool)?.1;
                if keys.is_empty() {
                    return None;
                }
                market.extend(keys.iter().copied());
                if let Some(base) = base_plans.get(pool) {
                    rolling_pages.extend(
                        keys.iter()
                            .copied()
                            .filter(|key| base.binary_search(key).is_err()),
                    );
                }
                if indexed.plan.dex == DexKind::OrcaWhirlpool
                    && let Some(oracle) =
                        dex::orca_whirlpool::adaptive_oracle(&indexed.bank, *pool).ok()?
                {
                    adaptive_oracles.push(AdaptiveOraclePair {
                        pool: *pool,
                        oracle,
                    });
                }
                if pools.len() == 3 {
                    for &key in keys {
                        exclusive_updates
                            .entry(key)
                            .and_modify(|previous| {
                                if *previous != Some(*pool) {
                                    *previous = None;
                                }
                            })
                            .or_insert(Some(*pool));
                    }
                }
                discovery.extend(
                    indexed
                        .bank
                        .entries()
                        .map(|(key, account)| (*key, account.clone())),
                );
            }
            // Either half can arrive last. Reprice the completed pair even
            // when only the fee changed and the bridge price is unchanged.
            for pair in &adaptive_oracles {
                exclusive_updates.insert(pair.pool, None);
                exclusive_updates.insert(pair.oracle, None);
            }
            // Discovery supplies addresses only; all quotes use the stream cache.
            let discovery = Bank::new(0, discovery);
            let mut keys = market.clone();
            keys.insert(CLOCK);
            if !wallet.probe {
                keys.insert(wallet.payer);
                keys.extend(wallet.lookup_addresses());
            }
            keys.extend(
                builder::payer_dependencies(&discovery, routes.first()?, wallet.payer)
                    .ok()?
                    .into_iter()
                    .filter(|key| !wallet.probe || *key != wallet.payer),
            );
            Some(Arc::new(MarketWork {
                pools,
                routes,
                watch: keys.into_iter().collect(),
                market_watch: market.into_iter().collect(),
                rolling_pages: rolling_pages.into_iter().collect(),
                adaptive_oracles,
                exclusive_updates,
            }))
        })
        .collect()
}

fn evaluate_market_group(
    frame: MarketFrame<'_>,
    bank: &Bank,
    work: &MarketWork,
    optimizer: &Optimizer,
    available_wsol: u64,
    bridge: Option<(&mut BridgeFilter, BridgeLane, Option<Pubkey>)>,
    quote: QuoteAdmission,
) -> Result<(Evaluation, u64), hot_path::HotPathError> {
    if frame.received_at.elapsed() > quote.max_age {
        return Err(hot_path::HotPathError::StaleFrame);
    }
    let Some((filter, lane, trigger)) = bridge.filter(|_| {
        work.pools.len() == 3
            && quote.input_policy.has_input_in_range(
                optimizer.min_amount_in, available_wsol, quote.max_trade_input_lamports,
            )
    })
    else {
        return Ok((
            hot_path::evaluate_with_cpi(
                frame,
                bank,
                &work.routes,
                optimizer,
                available_wsol,
                quote,
            )?,
            0,
        ));
    };
    let mut admitted = Vec::with_capacity(work.routes.len());
    let mut baseline = Vec::with_capacity(work.routes.len());
    for route in &work.routes {
        let decision = filter.classify(bank, route, trigger, lane);
        if decision.admitted() {
            admitted.push(*route);
            baseline.push(decision);
        }
    }
    let evaluation = hot_path::evaluate_with_cpi(
        frame,
        bank,
        &admitted,
        optimizer,
        available_wsol,
        quote,
    )?;
    for decision in baseline {
        filter.record(decision);
    }
    Ok((evaluation, (work.routes.len() - admitted.len()) as u64))
}

struct ShredQuoteContext<'a> {
    base_slot: u64,
    optimizer: &'a Optimizer,
    wsol: Pubkey,
    probe: bool,
    held_wsol: u64,
    quote: QuoteAdmission,
    plans: &'a Plans,
    protected_market: &'a [Pubkey],
}

struct SharedShredBank {
    bank: Arc<Bank>,
    rejected: BTreeMap<Pubkey, StreamBankError>,
}

fn admit_shred_at_dequeue(
    trigger: ShredTrigger,
    now: Instant,
    max_age: Duration,
    stats: &mut ShredQuoteStats,
) -> Option<(ShredTrigger, Duration)> {
    let age = now.saturating_duration_since(trigger.received_at);
    stats.triggers += 1;
    stats.trigger_queue.record(age);
    if age > max_age {
        stats.stale += 1;
        stats.stale_on_dequeue += 1;
        return None;
    }
    stats.admitted_trigger_queue.record(age);
    Some((trigger, age))
}

fn drain_shred_triggers(
    first: ShredTrigger,
    receiver: &mut mpsc::Receiver<ShredTrigger>,
    max_age: Duration,
    stats: &mut ShredQuoteStats,
) -> Vec<(ShredTrigger, Duration)> {
    let mut batch = Vec::new();
    let drained = std::iter::once(first).chain(std::iter::from_fn(|| receiver.try_recv().ok()));
    for trigger in drained.take(SHRED_TRIGGER_CAPACITY) {
        if let Some(admitted) = admit_shred_at_dequeue(trigger, Instant::now(), max_age, stats) {
            batch.push(admitted);
        }
    }
    batch.sort_unstable_by_key(|(trigger, _)| std::cmp::Reverse(trigger.received_at));
    batch
}

fn evaluate_shred(
    trigger: ShredTrigger,
    queue_age: Duration,
    cache: &StreamBank,
    by_pool: &ShredRoutesByPool,
    watched: &BTreeSet<Pubkey>,
    context: ShredQuoteContext<'_>,
    stats: &mut ShredQuoteStats,
) -> Vec<PendingShred> {
    let ShredQuoteContext {
        base_slot,
        optimizer,
        wsol,
        probe,
        held_wsol,
        quote,
        plans,
        protected_market,
    } = context;
    let max_age = quote.max_age;
    if trigger.received_at.elapsed() > max_age {
        stats.stale += 1;
        return Vec::new();
    }
    if base_slot == 0 || !matches!(trigger.slot.checked_sub(base_slot), Some(0..=3)) {
        stats.slot_rejected += 1;
        return Vec::new();
    }
    if !cache.relay_branch_compatible(base_slot, trigger.slot, trigger.parent_slot) {
        stats.fork_rejected += 1;
        return Vec::new();
    }
    let mut groups = BTreeMap::new();
    for pool in &trigger.watched_writable {
        for selected in by_pool.get(pool).into_iter().flatten() {
            let (_, routes) = groups
                .entry(&selected.work.pools)
                .or_insert((&selected.work, Vec::new()));
            for &route in &selected.routes {
                if !routes.contains(&route) {
                    routes.push(route);
                }
            }
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let lookup_keys: Vec<_> = trigger
        .transaction
        .message
        .address_table_lookups()
        .into_iter()
        .flatten()
        .map(|lookup| lookup.account_key)
        .collect();
    let lookup_bank = match cache.build_processed(&lookup_keys, &[], base_slot) {
        Ok(bank) => bank,
        Err(error) => {
            stats.snapshot_rejected += 1;
            count_snapshot_failure(&mut stats.snapshot_rejections, &error);
            return Vec::new();
        }
    };
    let Ok(Some(resolved)) =
        filter_watched_transaction(&trigger.transaction, &lookup_bank, trigger.slot, watched)
    else {
        stats.account_resolution_rejected += 1;
        return Vec::new();
    };
    let fallback = base_slot == trigger.slot;
    let mut swap_pools = resolved.watched_writable.clone();
    swap_pools.sort_unstable();
    let observed = if fallback {
        match cache.build_processed(&swap_pools, &swap_pools, base_slot) {
            Ok(bank) => Some(bank),
            Err(error) => {
                stats.snapshot_rejected += 1;
                count_snapshot_failure(&mut stats.snapshot_rejections, &error);
                None
            }
        }
    } else {
        None
    };
    let projection_slot = if fallback {
        cache.relay_predecessor_slot(trigger.slot, trigger.parent_slot)
    } else {
        Some(base_slot)
    };
    let mut evaluated = Vec::new();
    let pos = TxPosition {
        slot: trigger.slot,
        index: trigger.index,
    };
    let prediction = OnceCell::new();
    let project = |slot, stats: &mut ShredQuoteStats| {
        // Route peers and the executing wallet are validated in their own
        // snapshots. They cannot change this transaction's pool transition.
        let projection_watch: BTreeSet<_> = resolved
            .watched_writable
            .iter()
            .filter_map(|pool| plans.get(pool))
            .flat_map(|plan| plan.1.iter().copied())
            .collect();
        let projection_watch: Vec<_> = projection_watch.into_iter().collect();
        let keys: BTreeSet<_> = resolved
            .account_keys()
            .iter()
            .chain(&projection_watch)
            .copied()
            .collect();
        let keys: Vec<_> = keys.into_iter().collect();
        let base = match cache.build_relay_projection(&keys, &projection_watch, slot) {
            Ok(bank) => bank,
            Err(error) => {
                stats.snapshot_rejected += 1;
                count_snapshot_failure(&mut stats.snapshot_rejections, &error);
                return None;
            }
        };
        stats.projection_attempts += 1;
        match SpeculativeQuote::predict_from_relay(&base, &resolved, pos, protected_market) {
            Ok(projected) => {
                stats.projected += 1;
                if stats.projected <= 8 {
                    json_log(
                        json!({"stage":"SHRED_PROJECTION_ADMITTED","shred_slot":trigger.slot,
                        "base_slot":slot,"trigger_signature":trigger.signature.to_string(),
                        "pool":projected.pool.to_string(),"amount_in":projected.amount_in,
                        "predicted_amount_out":projected.predicted_amount_out}),
                    );
                }
                Some(projected)
            }
            Err(error) => {
                stats.projection_rejected += 1;
                if matches!(
                    error,
                    SpeculationError::MissingAccount(_)
                        | SpeculationError::Quote(dex::QuoteError::MissingAccount(_))
                ) {
                    stats.missing_accounts += 1;
                }
                let category = match &error {
                    SpeculationError::UnsupportedInstruction(shape) => *shape,
                    SpeculationError::RelaySideInstructionMarketWrite(_) => {
                        "side writes market account"
                    }
                    SpeculationError::RelayAlreadyApplied(_) => "already applied",
                    SpeculationError::RelayFutureAccount(_) => "future market account",
                    SpeculationError::RelayBankSlot => "bank slot",
                    SpeculationError::MissingAccount(_)
                    | SpeculationError::Quote(dex::QuoteError::MissingAccount(_)) => {
                        "missing account"
                    }
                    SpeculationError::InvalidAccount(_) => "invalid account",
                    SpeculationError::Slippage => "slippage",
                    SpeculationError::Arithmetic => "arithmetic or balance",
                    SpeculationError::UnsupportedDex(_) => "unsupported DEX",
                    SpeculationError::Quote(_) => "DEX quote error",
                    _ => "invalid input",
                };
                *stats.projection_rejections.entry(category).or_default() += 1;
                if stats.projection_rejected <= 8 {
                    json_log(
                        json!({"stage":"SHRED_PROJECTION_BLOCKED","shred_slot":trigger.slot,
                        "base_slot":slot,"trigger_signature":trigger.signature.to_string(),"reason":error.to_string()}),
                    );
                }
                None
            }
        }
    };
    let route_keys = OnceCell::new();
    let build_shared = |slot, effect: Option<&SpeculativeQuote>, stats: &mut ShredQuoteStats| {
        let (keys, markets) = route_keys.get_or_init(|| {
            let mut keys = BTreeSet::new();
            let mut markets = BTreeSet::new();
            let mut strict = BTreeSet::new();
            for (work, _) in groups.values() {
                keys.extend(work.watch.iter().copied());
                markets.extend(work.market_watch.iter().copied());
                strict.extend(
                    work.watch
                        .iter()
                        .copied()
                        .filter(|key| work.market_watch.binary_search(key).is_err()),
                );
            }
            (
                keys.into_iter().collect::<Vec<_>>(),
                markets.difference(&strict).copied().collect::<Vec<_>>(),
            )
        });
        match cache.build_relay_routes(keys, markets, slot) {
            Ok((mut bank, rejected)) => {
                if let Some(effect) = effect {
                    bank.overlay_market_rows(effect.market_writes());
                }
                stats.shared_route_banks += 1;
                Some(SharedShredBank {
                    bank: Arc::new(bank),
                    rejected,
                })
            }
            Err(error) => {
                stats.snapshot_rejected += 1;
                count_snapshot_failure(&mut stats.snapshot_rejections, &error);
                None
            }
        }
    };
    let observed_routes = OnceCell::new();
    let projected_routes = OnceCell::new();
    for (work, routes) in groups.values() {
        let started = Instant::now();
        if started.saturating_duration_since(trigger.received_at) > max_age {
            stats.stale += 1;
            break;
        }
        let observed_pool = observed.as_ref().and_then(|bank| {
            let pool_writes = work
                .pools
                .iter()
                .copied()
                .filter(|pool| {
                    swap_pools.binary_search(pool).is_ok()
                        && bank.account_observed_slot(pool) == Some(trigger.slot)
                })
                .filter_map(|pool| bank.account_transaction(&pool).map(|id| (pool, id)));
            let observed_pool = pool_writes
                .clone()
                .find_map(|(pool, id)| (id == trigger.signature.as_array()).then_some(pool));
            if observed_pool.is_none() && pool_writes.count() == 0 {
                stats.same_slot_no_pool_signature += 1;
            }
            observed_pool
        });
        let (view, pool, projected_effect) = if let Some(pool) = observed_pool {
            (
                observed_routes.get_or_init(|| build_shared(base_slot, None, stats)),
                pool,
                None,
            )
        } else {
            if fallback {
                stats.same_slot_unproved += 1;
            }
            let Some(slot) = projection_slot else {
                stats.same_slot_fallback_no_parent += 1;
                continue;
            };
            if fallback {
                stats.same_slot_fallback_attempted += 1;
            }
            let Some(projected) = prediction.get_or_init(|| project(slot, stats)) else {
                continue;
            };
            let pool = projected.pool;
            if work.pools.binary_search(&pool).is_err() {
                continue;
            }
            (
                projected_routes.get_or_init(|| build_shared(slot, Some(projected), stats)),
                pool,
                Some(projected),
            )
        };
        let Some(view) = view else {
            continue;
        };
        if let Some(error) = work
            .watch
            .iter()
            .filter(|key| work.rolling_pages.binary_search(key).is_err())
            .find_map(|key| view.rejected.get(key))
        {
            stats.snapshot_rejected += 1;
            count_snapshot_failure(&mut stats.snapshot_rejections, error);
            continue;
        }
        if observed_pool.is_some() {
            stats.same_slot_observed += 1;
        } else {
            stats.projected_groups += 1;
            stats.same_slot_fallback_projected += u64::from(fallback);
        }
        let bank = &view.bank;
        if work.oracle_snapshot_blocked(
            bank,
            QuoteSource::Shredstream,
            &mut stats.oracle_snapshot_groups_blocked,
        ) {
            continue;
        }
        let base_slot = bank.slot();
        let Some(base_write_version) = bank.account_observed_write_version(&CLOCK) else {
            stats.snapshot_rejected += 1;
            continue;
        };
        let available = available_wsol(bank, wsol, probe, held_wsol);
        let Some(account) = bank.get(&pool).cloned() else {
            continue;
        };
        let frame = MarketFrame::from_projection(
            pool,
            base_slot,
            base_write_version,
            &account,
            trigger.received_at,
        );
        let quote_started = Instant::now();
        let Ok(mut result) =
            hot_path::evaluate_with_cpi(frame, bank, routes, optimizer, available, quote)
        else {
            if trigger.received_at.elapsed() > max_age {
                stats.stale += 1;
            }
            continue;
        };
        let evaluated_at = Instant::now();
        stats
            .route_quote_compute
            .record(evaluated_at.saturating_duration_since(quote_started));
        stats
            .frame_to_quote
            .record(evaluated_at.saturating_duration_since(trigger.received_at));
        stats.evaluated += result.routes_considered as u64;
        stats.spot_rejected += result.spot_rejected as u64;
        stats.quote_unavailable += result.quote_unavailable as u64;
        stats.gross_rejected += result.gross_rejected as u64;
        stats.gross_above_cap += result.gross_above_cap as u64;
        stats.fee_rejected += result.fee_rejected as u64;
        let positives = result.candidates.len();
        result.candidates.retain(|candidate| {
            candidate.quote.legs.iter().all(|leg| {
                leg.traversed
                    .iter()
                    .all(|key| work.watch.binary_search(key).is_ok())
            })
        });
        stats.unwatched_quote_rows += (positives - result.candidates.len()) as u64;
        stats.positive += result.candidates.len() as u64;
        if result.candidates.is_empty() {
            continue;
        }
        let mut effect_keys = match projected_effect {
            Some(projected) => projected
                .market_writes()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            None => {
                let Ok(dex) = DexKind::from_program(account.owner) else {
                    continue;
                };
                let Ok(vaults) = indexer::vaults_for_pool(bank, dex, pool) else {
                    continue;
                };
                Vec::from([pool, vaults[0], vaults[1]])
            }
        };
        let Some(anchor) = effect_keys
            .iter()
            .position(|key| work.watch.binary_search(key).is_ok())
        else {
            continue;
        };
        effect_keys.swap(0, anchor);
        evaluated.push(PendingShred {
            work: Arc::clone(work),
            routes: result
                .candidates
                .into_iter()
                .map(|candidate| candidate.route)
                .collect(),
            slot: trigger.slot,
            parent_slot: trigger.parent_slot,
            signature: trigger.signature,
            effect_keys,
            received_at: trigger.received_at,
            timing: PacketTiming {
                frame_queue_us: queue_age.as_micros(),
                coalesced_first_to_last_us: 0,
                frame_to_processed_us: None,
                processed_queue_us: None,
                settled_group_eval_us: None,
                provisional_group_eval_us: None,
                shred_group_eval_us: Some(
                    evaluated_at.saturating_duration_since(started).as_micros(),
                ),
                processed_to_ranked_us: None,
            },
        });
    }
    evaluated
}

#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
struct PacketAccountBlock {
    account: Pubkey,
    category: &'static str,
    reason: String,
}

fn quote_account(error: &dex::QuoteError) -> Option<Pubkey> {
    match *error {
        dex::QuoteError::MissingAccount(key) | dex::QuoteError::InvalidAccount(key) => Some(key),
        _ => None,
    }
}

fn setup_account(error: &maintenance::SetupError) -> Option<Pubkey> {
    use maintenance::SetupError;
    match error {
        SetupError::UnknownAccount(key)
        | SetupError::MissingAccount(key)
        | SetupError::InvalidAccount(key) => Some(*key),
        SetupError::Mint(error) => quote_account(error),
        _ => None,
    }
}

fn check_traversed(bank: &Bank, candidate: &Candidate) -> Result<(), PacketAccountBlock> {
    for key in candidate.quote.legs.iter().flat_map(|leg| &leg.traversed) {
        if bank.get(key).is_none() {
            return Err(PacketAccountBlock {
                account: *key,
                category: "traversed",
                reason: dex::QuoteError::MissingAccount(*key).to_string(),
            });
        }
    }
    Ok(())
}

fn builder_account_block(
    error: &hot_path::HotPathError,
    ready: &ReadyBank,
    candidate: &Candidate,
) -> Option<PacketAccountBlock> {
    use builder::BuildError;
    use hot_path::HotPathError;
    let account = match error {
        HotPathError::Build(BuildError::MissingAccount(key) | BuildError::InvalidAccount(key))
        | HotPathError::Build(BuildError::NonemptyTransitAccount { address: key, .. }) => {
            Some(*key)
        }
        HotPathError::Build(BuildError::Quote(error)) | HotPathError::Quote(error) => {
            quote_account(error)
        }
        _ => None,
    }?;
    let category = if ready.required_accounts.contains(&account) {
        "required"
    } else if candidate
        .quote
        .legs
        .iter()
        .any(|leg| leg.traversed.contains(&account))
    {
        "traversed"
    } else {
        "builder_abi"
    };
    Some(PacketAccountBlock {
        account,
        category,
        reason: error.to_string(),
    })
}

fn log_packet_block(
    slot: u64,
    source: QuoteSource,
    error: &dyn std::error::Error,
    detail: Option<&PacketAccountBlock>,
) {
    json_log(
        json!({"stage":"PACKET_BLOCKED", "slot":slot, "quote_source":source,
        "reason":error.to_string(), "account":detail.map(|block| block.account.to_string()),
        "category":detail.map(|block| block.category)}),
    );
}

fn prepare_bank(
    bank: Arc<Bank>,
    work: Arc<MarketWork>,
    wallet_scope: WalletScope,
    source: QuoteSource,
) -> Result<ReadyBank, AnyError> {
    let wallet = if wallet_scope.probe {
        None
    } else {
        let rows = work
            .watch
            .iter()
            .map(|key| bank.get(key).cloned())
            .collect();
        Some(SetupSnapshot::from_rpc(bank.slot(), &work.watch, rows)?)
    };
    if bank.clock().is_none_or(|clock| clock.slot != bank.slot()) {
        return Err(PacketAccountBlock {
            account: CLOCK,
            category: "required",
            reason: "market bank and Clock slots differ".into(),
        }
        .into());
    }
    let mut required_accounts = BTreeSet::from([CLOCK]);
    let mut mints = BTreeSet::new();
    for pool in &work.pools {
        let plan =
            indexer::execution_pool_plan(&bank, *pool).map_err(|error| PacketAccountBlock {
                account: quote_account(&error).unwrap_or(*pool),
                category: "required",
                reason: error.to_string(),
            })?;
        for key in plan.required {
            if bank.get(&key).is_none() {
                return Err(PacketAccountBlock {
                    account: key,
                    category: "required",
                    reason: dex::QuoteError::MissingAccount(key).to_string(),
                }
                .into());
            }
            required_accounts.insert(key);
        }
        mints.extend(plan.mints);
    }
    let Some(wallet) = wallet else {
        let mints: Vec<_> = mints.into_iter().collect();
        let probe_bank = if source == QuoteSource::Shredstream {
            Err(bank)
        } else {
            Arc::try_unwrap(bank)
        }
        .unwrap_or_else(|shared| {
            Bank::new(
                shared.slot(),
                shared.entries().map(|(key, row)| (*key, row.clone())),
            )
        });
        let (bank, lookup, native_balance) = probe_wallet::project(
            probe_bank,
            &work.pools,
            &mints,
            wallet_scope.payer,
            wallet_scope.alt,
            PROBE_WSOL,
        )?;
        return Ok(ReadyBank {
            work,
            bank: Arc::new(bank),
            required_accounts,
            lookup: vec![lookup],
            native_balance,
            wsol_balance: PROBE_WSOL,
        });
    };
    for mint in mints {
        let status =
            maintenance::ata_status(&wallet, wallet_scope.payer, mint).map_err(|error| {
                PacketAccountBlock {
                    account: setup_account(&error).unwrap_or(mint),
                    category: "builder_abi",
                    reason: error.to_string(),
                }
            })?;
        if status.balance.is_none() {
            return Err(PacketAccountBlock {
                account: status.address,
                category: "builder_abi",
                reason: format!("canonical wallet ATA is missing for mint {mint}"),
            }
            .into());
        }
    }
    let wallet_status =
        maintenance::payer_status(&wallet, wallet_scope.payer).map_err(|error| {
            PacketAccountBlock {
                account: setup_account(&error).unwrap_or(wallet_scope.payer),
                category: "builder_abi",
                reason: error.to_string(),
            }
        })?;
    let mut lookup = Vec::new();
    for address in wallet_scope.lookup_addresses() {
        let block = |reason| PacketAccountBlock {
            account: address,
            category: "builder_abi",
            reason,
        };
        let table = maintenance::lookup_table_status(&wallet, address, wallet_scope.payer)
            .map_err(|error| block(error.to_string()))?
            .ok_or_else(|| block("configured own ALT does not exist in bank".into()))?;
        if table.active_addresses().is_empty() {
            return Err(block("configured own ALT contains no active addresses".into()).into());
        }
        lookup.push(AddressLookupTableAccount {
            key: address,
            addresses: table.active_addresses().to_vec(),
        });
    }
    Ok(ReadyBank {
        work,
        bank,
        required_accounts,
        lookup,
        native_balance: wallet_status.native_lamports,
        wsol_balance: wallet_status.wsol.balance.unwrap_or(0),
    })
}

struct FreshHash {
    value: BlockhashState,
    collected: Instant,
}

fn current_hash(hash: Option<&FreshHash>, slot: u64, max_age: Duration) -> Option<BlockhashState> {
    let hash = hash?;
    (hash.collected.elapsed() <= max_age && hash.value.context_slot.abs_diff(slot) <= 32)
        .then_some(hash.value)
}

fn actual_watch(
    plans: &super::observe::Plans,
    work: &[Arc<MarketWork>],
    additional_watch: &[Pubkey],
) -> Arc<[Pubkey]> {
    Arc::from(
        watched(plans)
            .into_iter()
            .chain(work.iter().flat_map(|entry| entry.watch.iter().copied()))
            .chain(additional_watch.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
    )
}

struct WatchUpdate {
    added: usize,
    removed: usize,
    backfill_queued: usize,
}

fn update_market_watch(
    cache: &mut StreamBank,
    subscription: &watch::Sender<Arc<[Pubkey]>>,
    next: Arc<[Pubkey]>,
    page_jobs: &mut BTreeMap<Pubkey, NewPage>,
) -> Option<WatchUpdate> {
    let previous = subscription.borrow().clone();
    if *previous == *next {
        return None;
    }
    cache.retain(&next);
    page_jobs.retain(|key, _| next.binary_search(key).is_ok());
    let mut added = 0;
    let mut backfill_queued = 0;
    for &key in next
        .iter()
        .filter(|key| previous.binary_search(key).is_err())
    {
        added += 1;
        if !cache.known(&key) {
            page_jobs.insert(key, NewPage::default());
            backfill_queued += 1;
        }
    }
    let removed = previous.len() + added - next.len();
    subscription.send_replace(next);
    Some(WatchUpdate {
        added,
        removed,
        backfill_queued,
    })
}

fn routes_by_account(work: &[Arc<MarketWork>]) -> RoutesByAccount {
    let mut by_account: RoutesByAccount = HashMap::new();
    for group in work {
        for &address in &group.market_watch {
            if address != CLOCK {
                by_account.entry(address).or_default().push(group.clone());
            }
        }
    }
    by_account
}

fn shred_routes_by_pool(
    work: &[Arc<MarketWork>],
    depth: impl Fn(&Pubkey) -> Option<u64>,
) -> ShredRoutesByPool {
    let mut ranked = HashMap::<_, Vec<_>>::new();
    for group in work {
        let Some(depth) = group.pools.iter().try_fold(u64::MAX, |depth_min, pool| {
            depth(pool).map(|row| row.min(depth_min))
        }) else {
            continue;
        };
        for &pool in &group.pools {
            ranked.entry(pool).or_default().extend(
                group
                    .routes
                    .iter()
                    .map(|&route| (Reverse(depth), route, group)),
            );
        }
    }
    ranked
        .into_iter()
        .map(|(pool, mut choices)| {
            choices.sort_unstable_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    a.1.legs()
                        .iter()
                        .map(|leg| (leg.pool, leg.mint_in))
                        .cmp(b.1.legs().iter().map(|leg| (leg.pool, leg.mint_in)))
                })
            });
            let mut selected = BTreeMap::<_, ShredPoolWork>::new();
            for (_, route, work) in choices.into_iter().take(MAX_SHRED_ROUTES_PER_POOL) {
                selected
                    .entry(&work.pools)
                    .or_insert_with(|| ShredPoolWork {
                        work: Arc::clone(work),
                        routes: Vec::new(),
                    })
                    .routes
                    .push(route);
            }
            (pool, selected.into_values().collect())
        })
        .collect()
}

fn next_verification_batch(watch: &[Pubkey], cursor: &mut usize) -> Vec<Pubkey> {
    if watch.is_empty() {
        return Vec::new();
    }
    let start = *cursor % watch.len();
    let end = (start + ACCOUNT_BATCH_LIMIT).min(watch.len());
    *cursor = end % watch.len();
    watch[start..end].to_vec()
}

fn merge_bootstrap(
    cache: &mut StreamBank,
    snapshot: WarmSnapshot,
    stats: &mut MarketRpcStats,
) -> Result<u64, AnyError> {
    let floor = snapshot
        .profile
        .min_context_slot
        .ok_or("empty market watch")?;
    let ceiling = snapshot
        .profile
        .max_context_slot
        .ok_or("empty market watch")?;
    stats.bootstraps += 1;
    stats.bootstrap_requests += snapshot.profile.batches.len() as u64;
    stats.bootstrap_keys = snapshot.profile.accounts_requested;
    stats.bootstrap_nulls = snapshot.profile.accounts_missing;
    json_log(
        json!({"stage":"STREAM_BANK_BOOTSTRAP","generation":cache.generation(),"profile":snapshot.profile}),
    );
    cache.set_replay_start(floor);
    cache.merge_seed(snapshot.accounts, cache.generation());
    Ok(ceiling)
}

struct MarketBootstrap {
    plans: Plans,
    work: Vec<Arc<MarketWork>>,
    watch: Arc<[Pubkey]>,
    seed: WarmSnapshot,
    replan_after_catchup: bool,
}

fn refresh_pool_plans<'a>(
    plans: &mut Plans,
    account_row: impl Fn(&Pubkey) -> Option<&'a AccountVersion>,
) -> bool {
    let pool_addresses: Vec<_> = plans.keys().copied().collect();
    let mut changed = false;
    for address in pool_addresses {
        if let Some(row) = account_row(&address)
            && let Some(account) = row.account.clone()
            && apply_pool_header_with_bitmap(plans, address, row.slot, account, |key| {
                account_row(key).and_then(|row| row.account.clone())
            })
            .is_some()
        {
            changed = true;
        }
    }
    changed
}

async fn bootstrap_market(
    rpc: &Rpc,
    index: &IndexSnapshot,
    wallet: WalletScope,
    stablecoin_bridges_only: bool,
    additional_watch: &[Pubkey],
) -> Result<MarketBootstrap, AnyError> {
    bootstrap_market_with(
        index,
        wallet,
        stablecoin_bridges_only,
        additional_watch,
        |keys| async move { stream_warmup::read_snapshot(rpc, &keys, None).await },
    )
    .await
}

async fn bootstrap_market_with<Read>(
    index: &IndexSnapshot,
    wallet: WalletScope,
    stablecoin_bridges_only: bool,
    additional_watch: &[Pubkey],
    mut read: impl FnMut(Arc<[Pubkey]>) -> Read,
) -> Result<MarketBootstrap, AnyError>
where
    Read: std::future::Future<Output = Result<WarmSnapshot, NetworkError>>,
{
    let mut plans = plans(index);
    let mut work = market_work(index, wallet, &plans, stablecoin_bridges_only);
    let mut pass = 0;
    loop {
        if work.is_empty() {
            return Err("no indexed route has a supported account plan".into());
        }
        pass += 1;
        let watch = actual_watch(&plans, &work, additional_watch);
        let seed = read(watch.clone()).await?;
        let fallback = (pass == MAX_BOOTSTRAP_PASSES).then(|| plans.clone());
        if !refresh_pool_plans(&mut plans, |key| seed.accounts.get(key)) {
            return Ok(MarketBootstrap {
                plans,
                work,
                watch,
                seed,
                replan_after_catchup: false,
            });
        }
        let next_work = market_work(index, wallet, &plans, stablecoin_bridges_only);
        let next_watch = actual_watch(&plans, &next_work, additional_watch);
        if *next_watch == *watch {
            return Ok(MarketBootstrap {
                plans,
                work: next_work,
                watch,
                seed,
                replan_after_catchup: false,
            });
        }
        if let Some(read_plans) = fallback {
            json_log(
                json!({"stage":"STREAM_BANK_BOOTSTRAP_FALLBACK","passes":pass,
                "read_watch_keys":watch.len(),"next_watch_keys":next_watch.len(),
                "seed_min_context_slot":seed.profile.min_context_slot,
                "seed_max_context_slot":seed.profile.max_context_slot}),
            );
            // Replay only the watch actually read. The new page plan is applied
            // after catch-up, and must earn coverage under the live filter.
            return Ok(MarketBootstrap {
                plans: read_plans,
                work,
                watch,
                seed,
                replan_after_catchup: true,
            });
        }
        work = next_work;
    }
}

fn connect_market(
    config: &laserstream::StreamConfig,
    watch: &watch::Sender<Arc<[Pubkey]>>,
    metrics: &Arc<StreamMetrics>,
    from_slot: u64,
    worker: &mut JoinSet<Result<(), AnyError>>,
    on_overflow: Option<laserstream::OverflowHook>,
) -> mpsc::Receiver<StreamEvent> {
    let (writer, reader) = mpsc::channel(1024);
    let watch = watch.subscribe();
    let config = config.clone();
    let metrics = metrics.clone();
    worker.spawn(async move {
        laserstream::run_seeded(config, watch, writer, metrics, from_slot, on_overflow)
            .await
            .map_err(AnyError::from)
    });
    reader
}

struct DequeuedMarketEvent {
    event: StreamEvent,
    dequeued_at: Instant,
    quote_expired: bool,
}

impl DequeuedMarketEvent {
    fn new(event: StreamEvent, dequeued_at: Instant, max_age: Duration) -> Self {
        let quote_expired = matches!(
            &event,
            StreamEvent::Account { address, received_at, is_startup: false, .. }
                if *address != CLOCK && dequeued_at.saturating_duration_since(*received_at) > max_age
        );
        Self {
            event,
            dequeued_at,
            quote_expired,
        }
    }
}

fn drain_market_events(
    first: StreamEvent,
    receiver: &mut mpsc::Receiver<StreamEvent>,
    live: bool,
    deadline: Instant,
    max_age: Duration,
) -> (Vec<DequeuedMarketEvent>, bool) {
    // Take the currently queued batch so a continuously refilled channel
    // cannot starve the other engine branches. Retain all canonical writes.
    let queued = if live { receiver.len() } else { 0 };
    let mut batch = Vec::with_capacity(queued + 1);
    batch.push(DequeuedMarketEvent::new(first, Instant::now(), max_age));
    for _ in 0..queued {
        if Instant::now() >= deadline {
            break;
        }
        match receiver.try_recv() {
            Ok(event) => batch.push(DequeuedMarketEvent::new(event, Instant::now(), max_age)),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => return (batch, true),
        }
    }
    (batch, live && receiver.is_closed() && receiver.is_empty())
}

fn frame_point(frame: MarketFrame<'_>, event: &StreamEvent) -> FramePoint {
    let StreamEvent::Account { bank_id, .. } = event else {
        unreachable!("market frame")
    };
    FramePoint {
        address: frame.address,
        slot: frame.slot,
        write_version: frame.write_version,
        bank_id: *bank_id,
    }
}

fn count_snapshot_failure(counters: &mut BTreeMap<&'static str, u64>, error: &StreamBankError) {
    let cause = match error {
        StreamBankError::Clock(_) => "CLOCK_MISSING",
        StreamBankError::Trigger(_) => "TRIGGER_SUPERSEDED",
        StreamBankError::Unprocessed(_) => "NO_PROCESSED_PARENT",
        StreamBankError::Future(..) => "NEWER_OBSERVED_WRITE",
        StreamBankError::Fork(_) => "FORK",
        StreamBankError::Lineage(..) => "LINEAGE_NOT_PROVEN",
        StreamBankError::Unknown(_) => "KEY_UNOBSERVED",
        StreamBankError::SeedConflict(..) => "RPC_STREAM_DISAGREEMENT",
    };
    *counters.entry(cause).or_default() += 1;
}

fn available_wsol(bank: &Bank, wsol: Pubkey, probe: bool, held: u64) -> u64 {
    let amount = if probe {
        PROBE_WSOL
    } else {
        bank.get(&wsol)
            .filter(|row| row.owner == maintenance::CLASSIC_TOKEN && !row.executable)
            .and_then(|row| row.data.get(64..72))
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes)
            .unwrap_or(0)
    };
    amount.saturating_sub(held)
}

fn json_log(event: serde_json::Value) {
    println!("{event}");
}

pub async fn run(
    settings: Settings,
    duration: Duration,
    request_live: bool,
) -> Result<(), AnyError> {
    run_mode(settings, duration, request_live, false).await
}

pub async fn run_probe(settings: Settings, duration: Duration) -> Result<(), AnyError> {
    if !settings.dry_run
        || !(Duration::from_secs(5)..=Duration::from_secs(1800)).contains(&duration)
    {
        return Err("market probe requires dry_run=true and 5–1800 seconds".into());
    }
    run_mode(settings, duration, false, true).await
}

async fn run_mode(
    settings: Settings,
    duration: Duration,
    request_live: bool,
    probe: bool,
) -> Result<(), AnyError> {
    if request_live == settings.dry_run {
        return Err("engine requires dry_run=true, or dry_run=false and explicit --live".into());
    }
    if request_live
        && settings
            .target_window
            .is_some_and(|target| target != duration)
    {
        return Err("live duration differs from target_window_seconds".into());
    }
    let live_limits = if request_live {
        Some(
            settings
                .live_limits
                .ok_or("engine requires both live limits")?,
        )
    } else {
        None
    };
    let input_cap = live_limits.map_or(u64::MAX, |limits| limits.max_trade_input_lamports);
    let tracker = Arc::new(match live_limits {
        Some(limits) => Tracker::with_window_stop_limits(
            tracker::MAX_IN_FLIGHT,
            tracker::PAIR_COOLDOWN,
            limits.max_trade_input_lamports,
            limits.max_session_revert_loss_lamports,
            Duration::from_millis(15),
        )?,
        None => Tracker::new(tracker::MAX_IN_FLIGHT, tracker::PAIR_COOLDOWN)?,
    });
    let (signer, wallet) = if probe {
        let signer = Keypair::new();
        let wallet = WalletScope {
            payer: signer.pubkey(),
            alt: Pubkey::new_unique(),
            additional_alts: [None; builder::MAX_LOOKUP_TABLES - 1],
            probe: true,
        };
        (signer, wallet)
    } else {
        let alt = settings.alt.ok_or("engine requires an existing own ALT")?;
        let signer = read_keypair_file(settings.engine_keypair_path()?)
            .map_err(|_| "cannot read engine keypair")?;
        if signer.pubkey() != settings.payer {
            return Err("engine signer differs from configured payer".into());
        }
        let mut additional_alts = [None; builder::MAX_LOOKUP_TABLES - 1];
        for (destination, &table) in additional_alts.iter_mut().zip(&settings.additional_alts) {
            *destination = Some(table);
        }
        (
            signer,
            WalletScope {
                payer: settings.payer,
                alt,
                additional_alts,
                probe: false,
            },
        )
    };
    let sender_provider = settings.sender.provider;
    let sender = Arc::new(settings.prepare_sender()?);
    let rpc = Arc::new(Rpc::new(&settings.rpc_endpoint)?);
    let cpi_program = settings.cpi_router.map(|router| router.program);
    if request_live && let Some(router) = settings.cpi_router {
        let slot =
            super::cpi_program::verify(&rpc, router, wallet.payer, wallet.lookup_addresses())
                .await?;
        json_log(
            json!({"stage":"CPI_PROGRAM_VERIFIED","program":router.program.to_string(),"finalized_slot":slot}),
        );
    }
    let shred_triggering = settings.shreds.is_some() && cpi_program.is_some();
    let shred_max_age = settings
        .sender
        .max_shred_hot_path
        .min(shred_hybrid::MAX_AGE);
    let parallel_triton_rpc = request_live && settings.sender.parallel_triton_rpc;
    if parallel_triton_rpc {
        rpc.validate_triton_trade_endpoint()?;
    }
    if probe {
        let payer = rpc.get_multiple_accounts(&[wallet.payer], None).await?;
        if payer
            .rows
            .first()
            .and_then(Option::as_ref)
            .is_some_and(|row| row.lamports != 0)
        {
            return Err("ephemeral probe payer has nonzero mainnet balance".into());
        }
    }
    let store = Arc::new(StateStore::default());
    let stablecoin_bridges_only = settings.stablecoin_bridges_only;
    let (mut index, ()) = tokio::try_join!(
        async {
            indexer::refresh_with_route_policy(
                &rpc,
                &store,
                &settings.pool_seeds,
                &settings.active_pairs,
                settings.min_sol_depth_lamports,
                settings.pump_program_accounts_rps,
                settings.max_active_pools,
                settings.max_discovery_swap_fee_bps,
                stablecoin_bridges_only,
                &settings.two_pool_excluded_mints,
            )
            .await
            .map_err(AnyError::from)
        },
        async { sender.warm().await.map_err(AnyError::from) },
    )?;
    let initial_hash = rpc.latest_blockhash().await?;
    let shred_lookup_keys: Vec<_> = if settings.shreds.is_some() {
        settings
            .alt
            .into_iter()
            .chain(settings.additional_alts.iter().copied())
            .collect()
    } else {
        Vec::new()
    };
    let MarketBootstrap {
        mut plans,
        work: initial,
        watch: initial_watch,
        seed: first,
        mut replan_after_catchup,
    } = bootstrap_market(
        &rpc,
        &index,
        wallet,
        stablecoin_bridges_only,
        &shred_lookup_keys,
    )
    .await?;
    let (shred_tx, mut shred_rx) = mpsc::channel(SHRED_TRIGGER_CAPACITY);
    let shred_observer = settings
        .shreds
        .map(|config| {
            let tracker = tracker.clone();
            super::shreds::observer::Observer::start(config, shred_tx, request_live, move || {
                if request_live
                    && let Err(error) = tracker.halt_on_channel_overflow("shred_trigger")
                {
                    eprintln!("shred trigger overflow stop: {error}");
                }
            })
        })
        .transpose()?;
    let mut shred_pool_keys = shred_observer
        .as_ref()
        .map(|_| Arc::new(index.pools.keys().copied().collect::<BTreeSet<_>>()));
    if probe {
        let two = initial
            .iter()
            .flat_map(|work| &work.routes)
            .filter(|route| route.legs().len() == 2)
            .count();
        let three = initial
            .iter()
            .flat_map(|work| &work.routes)
            .filter(|route| route.legs().len() == 3)
            .count();
        json_log(
            json!({"stage":"PROBE_CONFIGURED","dry_run":true,"payer":wallet.payer.to_string(),
            "wallet_and_alt":"local_model","payer_onchain_lamports":0,"max_model_wsol_lamports":PROBE_WSOL,
            "target_stream_seconds":duration.as_secs(),"active_pools":index.pools.len(),"watch_pubkeys":initial_watch.len(),
            "grpc_triggering":true,"shred_triggering":shred_triggering,
            "min_spot_edge_bps":settings.optimizer.min_spot_edge_bps,
            "max_shred_hot_path_ms":shred_max_age.as_secs_f64()*1000.0,
            "shred_requires_processed_effect":true,
            "shred_trigger_capacity":SHRED_TRIGGER_CAPACITY,"relay_ed25519_verification":false,
            "two_pool_directions":two,"three_pool_directions":three}),
        );
    }
    let (watch_tx, _) = watch::channel(initial_watch);
    let mut by_account = routes_by_account(&initial);
    let mut shred_routes = ShredRouteIndex::new(&index, &plans, &initial);
    let metrics = Arc::new(StreamMetrics::default());
    if let Some(limits) = live_limits {
        let market_pool_count = initial
            .iter()
            .flat_map(|group| &group.pools)
            .collect::<BTreeSet<_>>()
            .len();
        let [two_pool_directions, three_pool_directions] = initial
            .iter()
            .flat_map(|group| &group.routes)
            .fold([0usize; 2], |mut counts, route| {
                counts[route.legs().len() - 2] += 1;
                counts
            });
        json_log(
            json!({"stage":"LIVE_LIMITS_CONFIGURED","payer":wallet.payer.to_string(),
            "alt":wallet.alt.to_string(),"lookup_tables":wallet.lookup_addresses().map(|key|key.to_string()).collect::<Vec<_>>(),
            "target_window_seconds":duration.as_secs(),"limits":limits,
            "parallel_triton_rpc":parallel_triton_rpc,"triton_rpc_grpc_only":false,
            "cpi_compute_limit_two_pool":CPI_LIMIT_TWO,"cpi_compute_limit_three_pool":CPI_LIMIT_THREE,
            "grpc_triggering":true,"shred_triggering":shred_triggering,
            "min_tip_lamports":settings.optimizer.fees.min_tip_lamports,
            "tip_share_bps":settings.optimizer.fees.tip_share_bps,
            "min_spot_edge_bps":settings.optimizer.min_spot_edge_bps,
            "min_gross_profit_lamports":settings.optimizer.min_gross_profit_lamports,
            "max_gross_profit_lamports":settings.optimizer.max_gross_profit_lamports,
            "two_pool_excluded_mints":settings.two_pool_excluded_mints.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "two_pool_excluded_directions":index.graph.two_pool_excluded_directions(),
            "min_net_profit_lamports":settings.optimizer.fees.min_net_profit_lamports,
            "stop_mean_frame_to_post_ms":15.0,"stop_on_channel_overflow":true,"stop_on_required_account_cu_or_abi_revert":true,
            "max_hot_path_ms":settings.sender.max_hot_path.as_secs_f64()*1000.0,
            "max_shred_hot_path_ms":shred_max_age.as_secs_f64()*1000.0,
            "shred_requires_processed_effect":true,
            "shred_trigger_capacity":SHRED_TRIGGER_CAPACITY,
            "max_shred_routes_per_pool":MAX_SHRED_ROUTES_PER_POOL,
            "relay_ed25519_verification":false,
            "stablecoin_bridges_only":stablecoin_bridges_only,
            "priority_micro_lamports":settings.optimizer.fees.priority_micro_lamports,
            "max_active_pools":settings.max_active_pools,"min_sol_depth_lamports":settings.min_sol_depth_lamports,
            "max_discovery_swap_fee_bps":settings.max_discovery_swap_fee_bps,
            "indexed_pools":index.pools.len(),"market_pool_count":market_pool_count,
            "two_pool_directions":two_pool_directions,"three_pool_directions":three_pool_directions,
            "watch_pubkeys":watch_tx.borrow().len(),
            "transit_haircut_bps":settings.optimizer.transit_haircut_bps,
            "cpi_router_program":cpi_program.map(|program|program.to_string())}),
        );
    }
    let mut workers = JoinSet::<Result<(), AnyError>>::new();
    let (wallet_tx, wallet_rx) = watch::channel(None);
    if !probe {
        let wallet_rpc = rpc.clone();
        workers.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let result = wallet_summary(&wallet_rpc, wallet.payer).await;
                wallet_tx.send_replace(Some(result.map_err(|error| error.to_string())));
            }
        });
    }
    let warm_interval = settings.bank_refresh_interval;
    let mut market_rpc = MarketRpcStats {
        interval_ms: warm_interval.as_millis() as u64,
        ..Default::default()
    };
    let mut cache = StreamBank::default();
    cache.retain(&watch_tx.borrow());
    let from_slot = first.profile.min_context_slot.ok_or("empty market watch")?;
    let mut readiness_floor =
        merge_bootstrap(&mut cache, first, &mut market_rpc)?.max(initial_hash.context_slot);
    let mut stream_worker = JoinSet::new();
    let on_grpc_overflow = request_live.then(|| -> laserstream::OverflowHook {
        let tracker = tracker.clone();
        Arc::new(move |channel| {
            if let Err(error) = tracker.halt_on_channel_overflow(channel) {
                eprintln!("gRPC overflow stop: {error}");
            }
        })
    });
    let mut events = connect_market(
        &settings.stream,
        &watch_tx,
        &metrics,
        from_slot,
        &mut stream_worker,
        on_grpc_overflow.clone(),
    );
    let (hash_tx, hash_rx) = watch::channel(Some(FreshHash {
        value: initial_hash,
        collected: Instant::now(),
    }));
    let hash_rpc = rpc.clone();
    let hash_interval = settings.blockhash_interval;
    let hash_max_age = hash_interval + HASH_REFRESH_GRACE;
    workers.spawn(async move {
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + hash_interval, hash_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Ok(value) = hash_rpc.latest_blockhash().await {
                hash_tx.send_if_modified(|previous| {
                    if previous
                        .as_ref()
                        .is_some_and(|old| old.value.context_slot >= value.context_slot)
                    {
                        return false;
                    }
                    *previous = Some(FreshHash {
                        value,
                        collected: Instant::now(),
                    });
                    true
                });
            }
        }
    });
    let (index_tx, mut index_rx) = mpsc::channel(1);
    let index_rpc = rpc.clone();
    let index_interval = settings.index_refresh;
    let two_pool_excluded_mints = settings.two_pool_excluded_mints;
    let (seeds, pairs, depth, discovery_rps, max_pools, max_swap_fee) = (
        settings.pool_seeds,
        settings.active_pairs,
        settings.min_sol_depth_lamports,
        settings.pump_program_accounts_rps,
        settings.max_active_pools,
        settings.max_discovery_swap_fee_bps,
    );
    workers.spawn(async move {
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + index_interval, index_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match indexer::refresh_with_route_policy(
                &index_rpc,
                &store,
                &seeds,
                &pairs,
                depth,
                discovery_rps,
                max_pools,
                max_swap_fee,
                stablecoin_bridges_only,
                &two_pool_excluded_mints,
            )
            .await
            {
                Ok(next) => {
                    if index_tx.send(next).await.is_err() {
                        return Ok(());
                    }
                }
                Err(error) => eprintln!("pool index refresh: {error}"),
            }
        }
    });

    let settle_rpc = rpc.clone();
    let settle_tracker = tracker.clone();
    let settlement = (!settings.dry_run).then(|| {
        tokio::spawn(async move {
            settle_tracker.run(&settle_rpc).await;
        })
    });
    let archive = request_live
        .then(|| PostQuoteArchive::start(POST_QUOTE_ARCHIVE_CAPACITY))
        .transpose()?;
    let mut submissions = JoinSet::new();
    let mut pending = FrameGroups::new();
    let mut shred_hybrid = ShredHybrid::default();
    let mut delayed = BTreeMap::<u64, BTreeMap<Pubkey, MarketUpdate>>::new();
    let mut claims = SlotClaims::default();
    let mut bridge_filter = BridgeFilter::default();
    let mut vault_block_samples = 0;
    let mut clock_slots = BTreeSet::new();
    let mut rolling_slots = BTreeSet::new();
    let mut page_jobs = BTreeMap::<Pubkey, NewPage>::new();
    let mut reads = JoinSet::new();
    let mut pages_in_flight = false;
    let mut verification_in_flight = false;
    let mut pending_verification: Option<(u64, WarmSnapshot)> = None;
    let mut reconcile_cursor = 0;
    let mut last_closed = 0;
    let mut shred_base_ready = false;
    let mut last_finalized = 0_u64;
    let mut latest_account_slot = 0;
    let mut dry_signed = 0_u64;
    let mut report = ProbeStats::default();
    let mut stream_started: Option<Instant> = None;
    let mut consecutive_recoveries = 0;
    let mut reason = "DEADLINE";
    let mut deadline = Instant::now()
        .checked_add(duration)
        .ok_or("invalid engine duration")?;
    let accepting = Arc::new(AtomicBool::new(true));
    let admission_epoch = Arc::new(AtomicU64::new(0));
    let wsol = maintenance::canonical_ata(
        wallet.payer,
        maintenance::WSOL_MINT,
        maintenance::CLASSIC_TOKEN,
    )?;
    let end = tokio::time::sleep_until(tokio::time::Instant::from_std(if probe || request_live {
        Instant::now() + Duration::from_secs(15)
    } else {
        deadline
    }));
    tokio::pin!(end);
    let period = Duration::from_secs(60);
    let mut progress = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    progress.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut budget_check = tokio::time::interval(Duration::from_millis(400));
    budget_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut window_stop = tracker.subscribe_window_stop();
    let mut verify =
        tokio::time::interval_at(tokio::time::Instant::now() + warm_interval, warm_interval);
    verify.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let quote_admission = QuoteAdmission {
        max_age: if request_live {
            settings.sender.max_hot_path
        } else {
            MAX_FRAME_AGE
        },
        via_cpi: cpi_program.is_some(),
        input_policy: settings.input_policy,
        max_trade_input_lamports: input_cap,
    };
    let shred_quote_admission = QuoteAdmission {
        max_age: shred_max_age,
        via_cpi: true,
        ..quote_admission
    };

    let result: Result<(), AnyError> = async {
        let mut yield_to_market = false;
        'engine: loop {
            // Give a pending canonical Bank update a turn after each shred batch.
            let prioritize_shreds = shred_triggering
                && (!yield_to_market || (events.is_empty() && !events.is_closed()));
            let mut action = tokio::select! {
                biased;
                stop = window_stop.wait_for(Option::is_some), if request_live => {
                    let stop = *stop?;
                    reason = "WINDOW_STOP_TRIGGERED";
                    accepting.store(false, Ordering::Release);
                    json_log(json!({"stage":"TRADING_HALTED","reason":reason,"window_stop":stop,
                        "mean_frame_to_post_ms":tracker.mean_frame_to_post_ms()?,"fee_budget":tracker.fee_budget()?}));
                    break;
                },
                _ = &mut end => {
                    if (probe || request_live) && stream_started.is_none() {
                        reason = "STREAM_START_TIMEOUT";
                        return Err("no caught-up market gRPC stream within 15 seconds".into());
                    }
                    break;
                }
                _ = tokio::signal::ctrl_c() => { reason = "INTERRUPTED"; break; },
                _ = budget_check.tick(), if request_live => {
                    if !accepting.load(Ordering::Acquire) {
                        reason = "QUOTE_SNAPSHOT_ARCHIVE_ERROR";
                        return Err("failed to journal a posted quote snapshot".into());
                    }
                    let budget = tracker.fee_budget()?;
                    if budget.halted {
                        reason = "REVERT_BUDGET_HALTED";
                        accepting.store(false, Ordering::Release);
                        json_log(json!({"stage":"TRADING_HALTED","reason":reason,"fee_budget":budget}));
                        break;
                    }
                    Action::None
                },
                _ = progress.tick() => {
                    let stream = metrics.snapshot();
                    let balance = match wallet_rx.borrow().as_ref() {
                        Some(Ok(sample)) => json!(sample),
                        Some(Err(error)) => json!({"error":error}),
                        None => serde_json::Value::Null,
                    };
                    json_log(json!({"stage":if probe { "PROBE_PROGRESS" } else { "ENGINE_TELEMETRY" },
                        "dry_run":settings.dry_run,"live_seconds":stream_started.map(|t|t.elapsed().as_secs_f64()),
                        "processed_slot":(last_closed != 0).then_some(last_closed),"latest_account_slot":(latest_account_slot != 0).then_some(latest_account_slot),
                        "stream_mb":stream.received_grpc_body_mb.unwrap_or(stream.uncompressed_protobuf_bytes as f64/1_000_000.0),
                        "triton_stream_cost_estimate_usd":stream.estimated_triton_traffic_usd,
                        "wallet":balance,"trades":tracker.counters()?,"stats":report,"stream":stream,"market_rpc":market_rpc,"rpc_requests_started":rpc.requests_started(),"rpc_429_count":rpc.rate_limit_hits()}));
                    Action::None
                },
                Some(task) = workers.join_next() => { task??; return Err("engine background task exited".into()); },
                Some(outcome) = submissions.join_next(), if !submissions.is_empty() => { outcome?; Action::None },
                _ = verify.tick(), if !verification_in_flight && pending_verification.is_none() => {
                    let keys = next_verification_batch(&watch_tx.borrow(), &mut reconcile_cursor);
                    if !keys.is_empty() {
                        verification_in_flight = true;
                        market_rpc.verification_requests += 1;
                        let rpc = rpc.clone();
                        let generation = cache.generation();
                        reads.spawn(async move {
                            MarketRead::Verify(generation, stream_warmup::read_snapshot(&rpc, &keys, None).await)
                        });
                    }
                    Action::None
                }
                Some(read) = reads.join_next(), if !reads.is_empty() => {
                    match read? {
                        MarketRead::Pages(generation, keys, result) => {
                            pages_in_flight = false;
                            if generation != cache.generation() { continue; }
                            match result {
                                Ok(mut snapshot) => {
                                    snapshot.accounts.retain(|key, row| page_jobs.get(key)
                                        .and_then(|job| job.coverage_floor).is_some_and(|floor| row.slot >= floor));
                                    market_rpc.pages_read += snapshot.accounts.len() as u64;
                                    market_rpc.page_nulls += snapshot.accounts.values().filter(|row| row.account.is_none()).count() as u64;
                                    for key in snapshot.accounts.keys() { page_jobs.remove(key); }
                                    let bitmap_arrived = snapshot.accounts.values().any(|row| {
                                        row.account.as_ref().and_then(rolling_bitmap_pool).is_some()
                                    });
                                    cache.merge_seed(snapshot.accounts, generation);
                                    if bitmap_arrived && refresh_pool_plans(&mut plans, |key| cache.latest(key)) {
                                        let groups = market_work(&index, wallet, &plans, stablecoin_bridges_only);
                                        let next = actual_watch(&plans, &groups, &shred_lookup_keys);
                                        by_account = routes_by_account(&groups);
                                        shred_routes = ShredRouteIndex::new(&index, &plans, &groups);
                                        let _ = update_market_watch(&mut cache, &watch_tx, next, &mut page_jobs);
                                    }
                                }
                                Err(error) => {
                                    market_rpc.page_rpc_errors += 1;
                                    for key in keys {
                                        if let Some(job) = page_jobs.get_mut(&key) {
                                            job.retry_at_finalized = last_finalized.saturating_add(8);
                                        }
                                    }
                                    json_log(json!({"stage":"STREAM_PAGE_RPC_ERROR","error":error.to_string()}));
                                }
                            }
                            Action::None
                        }
                        MarketRead::Verify(generation, result) => {
                            verification_in_flight = false;
                            match result {
                                Ok(snapshot) => {
                                    pending_verification = Some((generation, snapshot));
                                }
                                Err(error) => {
                                    market_rpc.verification_errors += 1;
                                    json_log(json!({"stage":"STREAM_BANK_VERIFY_ERROR","error":error.to_string()}));
                                }
                            }
                            Action::None
                        }
                    }
                }
                Some(next) = index_rx.recv() => {
                    let mut next_plans = super::observe::plans(&next);
                    for (&pool, row) in &mut next_plans {
                        if let Some(old) = plans.get(&pool).filter(|old| old.0 >= row.0) { *row = old.clone(); }
                    }
                    let groups = market_work(&next, wallet, &next_plans, stablecoin_bridges_only);
                    let next_watch = actual_watch(&next_plans, &groups, &shred_lookup_keys);
                    // Pending groups refer to the prior graph even when its watch is unchanged.
                    pending.clear();
                    shred_hybrid.reset();
                    bridge_filter.clear();
                    admission_epoch.fetch_add(1, Ordering::AcqRel);
                    plans = next_plans;
                    if let Some(keys) = &mut shred_pool_keys {
                        *keys = Arc::new(next.pools.keys().copied().collect());
                    }
                    index = next;
                    by_account = routes_by_account(&groups);
                    shred_routes = ShredRouteIndex::new(&index, &plans, &groups);
                    if let Some(update) = update_market_watch(&mut cache, &watch_tx, next_watch, &mut page_jobs) {
                        json_log(json!({"stage":"STREAM_INDEX_WATCH_UPDATED","generation":cache.generation(),
                            "added":update.added,"removed":update.removed,"backfill_queued":update.backfill_queued}));
                    }
                    Action::None
                }
                Some(trigger) = shred_rx.recv(), if prioritize_shreds => {
                    yield_to_market = true;
                    let batch = drain_shred_triggers(
                        trigger, &mut shred_rx, shred_max_age, &mut report.shreds,
                    );
                    if batch.is_empty() { Action::None } else { Action::Shreds(batch) }
                },
                event = events.recv() => {
                    yield_to_market = false;
                    if probe && metrics.bytes() >= PROBE_STREAM_BYTES {
                        reason = "STREAM_BYTE_CAP";
                        break;
                    }
                    let (inbox, disconnected) = match event {
                        Some(first) => drain_market_events(first, &mut events, request_live,
                            end.deadline().into_std(), quote_admission.max_age),
                        None => (Vec::new(), true),
                    };
                    let count = inbox.len() as u64;
                    let mut inbox = inbox.into_iter();
                    let mut batch = MarketDispatch::default();
                    let action = loop {
                        let Some(DequeuedMarketEvent { event, dequeued_at, quote_expired }) = inbox.next() else {
                            if disconnected {
                                if let Some(task) = stream_worker.join_next().await {
                                    task??;
                                }
                                break Action::Rebootstrap("RECONNECT");
                            }
                            break Action::Market(batch);
                        };
                        if Instant::now() >= end.deadline().into_std() {
                            if (probe || request_live) && stream_started.is_none() {
                                reason = "STREAM_START_TIMEOUT";
                                return Err("no caught-up market gRPC stream within 15 seconds".into());
                            }
                            break 'engine;
                        }
                        match &event {
                            StreamEvent::Account { address, slot, write_version, account, bank_id, signature, is_startup: false, received_at, .. } => {
                                let (address, slot) = (*address, *slot);
                                shred_hybrid.observe(address, slot, *write_version);
                                let observation = cache.account_with_provenance(address, AccountVersion {
                                    slot, write_version: Some(*write_version), account: account.clone()
                                }, *bank_id, *signature, *received_at);
                                if shred_hybrid.active() && cache.slot_invalid(slot) {
                                    shred_hybrid.reset();
                                }
                                let Some(market_received_at) = observation else {
                                    continue;
                                };
                                if shred_hybrid.pending() {
                                    batch.hybrid_changed.insert(address);
                                }
                                if address == CLOCK {
                                    report.clock_frames += 1;
                                    let valid = account.as_ref().and_then(Bank::decode_clock).is_some_and(|clock| clock.slot == slot);
                                    if !valid {
                                        report.clock_slot_mismatch_updates += 1;
                                        clock_slots.remove(&slot);
                                        continue;
                                    }
                                    clock_slots.insert(slot);
                                    if let Some(mut frames) = delayed.remove(&slot) {
                                        report.market_batch.retain_fresh_updates(
                                            &mut frames, Instant::now(), quote_admission.max_age,
                                        );
                                        for (address, update) in frames {
                                            report.market_batch.coalesced_account_updates += u64::from(batch.queue(slot, address, update));
                                        }
                                    }
                                } else {
                                    latest_account_slot = latest_account_slot.max(slot);
                                    let rolling_pool = if plans.contains_key(&address) {
                                        Some(address)
                                    } else {
                                        account.as_ref().and_then(rolling_bitmap_pool)
                                    };
                                    if let Some(pool) = rolling_pool
                                        && let Some(row) = cache.latest(&pool)
                                        && let Some(header) = row.account.clone()
                                        && apply_pool_header_with_bitmap(&mut plans, pool, row.slot, header, |key| {
                                            cache.latest(key).and_then(|row| row.account.clone())
                                        }).is_some() {
                                        let groups = market_work(&index, wallet, &plans, stablecoin_bridges_only);
                                        let next = actual_watch(&plans, &groups, &shred_lookup_keys);
                                        by_account = routes_by_account(&groups);
                                        shred_routes = ShredRouteIndex::new(&index, &plans, &groups);
                                        if update_market_watch(&mut cache, &watch_tx, next, &mut page_jobs).is_some() {
                                            rolling_slots.insert(slot);
                                        }
                                    }
                                    if slot < readiness_floor || slot <= last_closed || !by_account.contains_key(&address) {
                                        continue;
                                    }
                                    report.market_frames += 1;
                                    let queue_age = dequeued_at.saturating_duration_since(*received_at);
                                    report.timing.market_queue.record(queue_age);
                                    // Delayed provenance may carry the timestamp of older bytes.
                                    if quote_expired || dequeued_at.saturating_duration_since(market_received_at) > quote_admission.max_age {
                                        report.market_batch.stale_on_dequeue += 1;
                                        continue;
                                    }
                                    report.timing.admitted_market_queue.record(queue_age);
                                    let update = MarketUpdate::new(event, dequeued_at, market_received_at);
                                    if clock_slots.contains(&slot) {
                                        report.market_batch.coalesced_account_updates += u64::from(batch.queue(slot, address, update));
                                    } else {
                                        report.frames_deferred_for_clock += 1;
                                        let superseded = queue_latest_account(delayed.entry(slot).or_default(), address, update);
                                        report.market_batch.coalesced_account_updates += u64::from(superseded);
                                    }
                                }
                            }
                            StreamEvent::Slot { slot, parent, status: SlotStatus::SlotProcessed, bank_id, received_at } => {
                                batch.hybrid_proof_changed = shred_hybrid.pending();
                                if cache.processed(*slot, *parent, *bank_id) {
                                    admission_epoch.fetch_add(1, Ordering::AcqRel);
                                }
                                let previous_closed = last_closed;
                                last_closed = last_closed.max(*slot);
                                let floor = last_closed.saturating_sub(MAX_BUFFERED_SLOTS);
                                clock_slots.retain(|slot| *slot >= floor);
                                rolling_slots.retain(|slot| *slot >= last_finalized);
                                delayed.retain(|&slot, frames| {
                                    if slot >= floor { true } else {
                                        report.frames_without_clock += frames.len() as u64;
                                        false
                                    }
                                });
                                pending.retain(|&slot, _| slot >= floor);
                                if *slot >= readiness_floor && *slot > previous_closed {
                                    // Stream headers have already advanced rolling_slots in the account branch.
                                    // Reconcile bootstrap-only headers from finalized RPC evidence here.
                                    if std::mem::take(&mut replan_after_catchup)
                                        && refresh_pool_plans(&mut plans, |key| cache.latest(key)
                                            .filter(|row| row.write_version.is_none() && row.slot <= *slot)) {
                                        let work = market_work(&index, wallet, &plans, stablecoin_bridges_only);
                                        let next = actual_watch(&plans, &work, &shred_lookup_keys);
                                        pending.clear();
                                        shred_hybrid.reset();
                                        bridge_filter.clear();
                                        admission_epoch.fetch_add(1, Ordering::AcqRel);
                                        by_account = routes_by_account(&work);
                                        shred_routes = ShredRouteIndex::new(&index, &plans, &work);
                                        if let Some(update) = update_market_watch(&mut cache, &watch_tx, next, &mut page_jobs) {
                                            json_log(json!({"stage":"STREAM_BANK_BOOTSTRAP_CATCHUP_WATCH_UPDATED","slot":slot,
                                                "added":update.added,"removed":update.removed,"backfill_queued":update.backfill_queued}));
                                        }
                                    }
                                    shred_base_ready = true;
                                    if let (Some(observer), Some(pools)) = (&shred_observer, &shred_pool_keys) {
                                        let lookup_bank = Bank::new(*slot, shred_lookup_keys.iter().filter_map(|&key| {
                                            let row = cache.latest(&key).filter(|row| row.slot <= *slot)?;
                                            row.account.clone().map(|account| (key, account))
                                        }));
                                        observer.publish_processed(Arc::clone(pools), lookup_bank);
                                    }
                                    report.processed_slots += 1;
                                    consecutive_recoveries = 0;
                                    if stream_started.is_none() {
                                        let first = Instant::now();
                                        stream_started = Some(first);
                                        if probe || request_live {
                                            deadline = first + duration;
                                            end.as_mut().reset(tokio::time::Instant::from_std(deadline));
                                            json_log(json!({"stage":if probe { "PROBE_STREAM_STARTED" } else { "LIVE_STREAM_STARTED" },
                                                "target_seconds":duration.as_secs(),"slot":slot}));
                                        }
                                    }
                                }
                                let now = Instant::now();
                                let mut groups = pending.remove(slot).unwrap_or_default();
                                groups.retain(|_, group| {
                                    let stale = report.market_batch.skip_stale(
                                        &group.update, QuoteSource::Settled, now, quote_admission.max_age
                                    );
                                    if stale && let Some(duration) = received_at.checked_duration_since(group.update.market_received_at) {
                                        report.timing.frame_to_processed.record(duration);
                                    }
                                    report.settled_frame_expired += u64::from(stale);
                                    !stale
                                });
                                if let Some(mut updates) = batch.ready.remove(slot) {
                                    report.market_batch.retain_fresh_updates(&mut updates, now, quote_admission.max_age);
                                    let (latest, folded) = collect_groups(updates, &by_account);
                                    report.market_batch.coalesced_settled_groups += folded;
                                    for group in latest.into_values() {
                                        report.market_batch.coalesced_settled_groups += u64::from(merge_group(&mut groups, group));
                                    }
                                }
                                batch.closed.push(ClosedSlot { slot: *slot, received_at: *received_at, dequeued_at, groups });
                            }
                            StreamEvent::Slot { slot, parent, status: SlotStatus::SlotFinalized, bank_id, .. } => {
                                cache.finalized(*slot, *parent, *bank_id);
                                if shred_hybrid.active() && cache.slot_invalid(*slot) {
                                    shred_hybrid.reset();
                                }
                                last_finalized = last_finalized.max(*slot);
                            }
                            StreamEvent::Slot { slot, status: SlotStatus::SlotDead, .. } => {
                                cache.dead(*slot);
                                bridge_filter.clear();
                                admission_epoch.fetch_add(1, Ordering::AcqRel);
                                pending.remove(slot);
                                delayed.remove(slot);
                                clock_slots.remove(slot);
                                batch.ready.remove(slot);
                                batch.closed.retain(|closed| closed.slot != *slot);
                                if rolling_slots.contains(slot) {
                                    break Action::Rebootstrap("DEAD_ROLLING_WINDOW");
                                }
                            }
                            StreamEvent::Slot { slot, parent, status: SlotStatus::SlotCreatedBank
                                | SlotStatus::SlotFirstShredReceived | SlotStatus::SlotCompleted
                                | SlotStatus::SlotConfirmed, bank_id, .. } => {
                                batch.hybrid_proof_changed = shred_hybrid.pending();
                                if cache.observe_provisional_slot(*slot, *parent, *bank_id) {
                                    admission_epoch.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                            StreamEvent::WatchApplied { addresses, observed_through } => {
                                batch.hybrid_proof_changed = shred_hybrid.pending();
                                if Arc::ptr_eq(addresses, &watch_tx.borrow()) {
                                    let floor = observed_through.saturating_add(1);
                                    cache.cover_keys(addresses, floor);
                                    for (&key, request) in &mut page_jobs {
                                        if request.coverage_floor.is_none() && addresses.binary_search(&key).is_ok() {
                                            request.coverage_floor = Some(floor);
                                        }
                                    }
                                }
                            }
                            StreamEvent::Stalled { .. } => {
                                shred_base_ready = false;
                                shred_hybrid.reset();
                                admission_epoch.fetch_add(1, Ordering::AcqRel);
                            }
                            _ => {}
                        }
                    };
                    report.market_batch.batches += 1;
                    report.market_batch.events += count;
                    report.market_batch.max_events = report.market_batch.max_events.max(count);
                    action
                }
            };
            if pending_verification.as_ref().is_some_and(|(generation, snapshot)| {
                *generation != cache.generation()
                    || snapshot.profile.max_context_slot.is_none_or(|slot| slot <= last_finalized)
            }) && let Some((generation, snapshot)) = pending_verification.take()
                && generation == cache.generation()
            {
                let mut mismatches = Vec::new();
                for (key, row) in &snapshot.accounts {
                    if let Some(local) = cache.at_finalized(key, row.slot) {
                        market_rpc.verification_compared += 1;
                        if local.account != row.account {
                            mismatches.push((key.to_string(), row.slot));
                        }
                    }
                }
                market_rpc.verification_mismatches += mismatches.len() as u64;
                if !mismatches.is_empty() {
                    json_log(json!({"stage":"STREAM_BANK_DIVERGED","accounts_and_slots":mismatches}));
                    action = Action::Rebootstrap("VERIFICATION_MISMATCH");
                }
            }
            if let Action::Rebootstrap(cause) = action {
                admission_epoch.fetch_add(1, Ordering::AcqRel);
                stream_worker.shutdown().await;
                reads.shutdown().await;
                pending.clear();
                shred_hybrid.reset();
                delayed.clear();
                clock_slots.clear();
                rolling_slots.clear();
                page_jobs.clear();
                cache.reset();
                if let Some(observer) = &shred_observer { observer.reset(); }
                bridge_filter.clear();
                pages_in_flight = false;
                verification_in_flight = false;
                pending_verification = None;
                consecutive_recoveries += 1;
                if consecutive_recoveries > MAX_STREAM_RECOVERIES_WITHOUT_PROGRESS {
                    return Err("stream could not recover a continuous market snapshot".into());
                }
                json_log(json!({"stage":"STREAM_REBOOTSTRAP","reason":cause,"generation":cache.generation()}));
                let refreshed = tokio::select! {
                    _ = &mut end => {
                        if (probe || request_live) && stream_started.is_none() {
                            reason = "STREAM_START_TIMEOUT";
                            return Err("market gRPC stream could not recover within 15 seconds".into());
                        }
                        break;
                    }
                    _ = tokio::signal::ctrl_c() => { reason = "INTERRUPTED"; break; },
                    result = bootstrap_market(&rpc, &index, wallet, stablecoin_bridges_only, &shred_lookup_keys) => result?,
                };
                let MarketBootstrap {
                    plans: next_plans, work: groups, watch, seed: snapshot, replan_after_catchup: replan,
                } = refreshed;
                let from_slot = snapshot.profile.min_context_slot.ok_or("empty market watch")?;
                plans = next_plans;
                replan_after_catchup = replan;
                by_account = routes_by_account(&groups);
                shred_routes = ShredRouteIndex::new(&index, &plans, &groups);
                cache.retain(&watch);
                watch_tx.send_replace(watch);
                readiness_floor = merge_bootstrap(&mut cache, snapshot, &mut market_rpc)?
                    .max(latest_account_slot)
                    .max(hash_rx.borrow().as_ref().map_or(0, |hash| hash.value.context_slot));
                last_closed = 0;
                shred_base_ready = false;
                last_finalized = 0;
                metrics.record_managed_reconnect();
                events = connect_market(&settings.stream, &watch_tx, &metrics, from_slot, &mut stream_worker, on_grpc_overflow.clone());
                continue;
            }

            if !pages_in_flight {
                let ready_pages: Vec<_> = page_jobs.iter()
                    .filter(|(_, job)| job.coverage_floor.is_some_and(|floor| floor <= last_finalized)
                        && job.retry_at_finalized <= last_finalized)
                    .take(ACCOUNT_BATCH_LIMIT)
                    .map(|(&key, _)| key)
                    .collect();
                if let Some(minimum) = ready_pages.iter().filter_map(|key| page_jobs[key].coverage_floor).max() {
                    let rpc = rpc.clone();
                    let generation = cache.generation();
                    market_rpc.page_requests += 1;
                    pages_in_flight = true;
                    reads.spawn(async move {
                        let outcome = stream_warmup::read_snapshot(&rpc, &ready_pages, Some(minimum)).await;
                        MarketRead::Pages(generation, ready_pages, outcome)
                    });
                }
            }
            let (dispatch, shreds) = match action {
                Action::Market(dispatch) => (dispatch, Vec::new()),
                Action::Shreds(batch) => (MarketDispatch::default(), batch),
                Action::None | Action::Rebootstrap(_) => continue,
            };
            let MarketDispatch { ready, closed, hybrid_changed, hybrid_proof_changed } = dispatch;
            let mut evaluated = Vec::new();
            let mut ranked = Vec::new();
            let mut settled_dequeued_at = None;
            if let Some(watched) = &shred_pool_keys
                && shred_base_ready
                && (!shreds.is_empty() || shred_hybrid.pending())
            {
                let held = tracker.held_funding()?.wsol_lamports;
                let retry_all = !shreds.is_empty() || hybrid_proof_changed;
                for (trigger, queue_age) in shreds {
                    claims.advance(trigger.slot);
                    for group in evaluate_shred(
                        trigger, queue_age, &cache, &shred_routes.by_pool, watched,
                        ShredQuoteContext { base_slot: last_closed, optimizer: &settings.optimizer,
                            wsol, probe, held_wsol: held, quote: shred_quote_admission,
                            plans: &plans, protected_market: &shred_routes.protected_market },
                        &mut report.shreds,
                    ) {
                        if !shred_hybrid.queue(group, shred_max_age, &mut report.shreds) && request_live {
                            tracker.halt_on_channel_overflow("hybrid_pending")?;
                        }
                    }
                }
                for (group, candidates) in shred_hybrid.confirm(
                    &cache,
                    &ShredQuoteContext { base_slot: last_closed, optimizer: &settings.optimizer,
                        wsol, probe, held_wsol: held, quote: shred_quote_admission,
                        plans: &plans, protected_market: &shred_routes.protected_market },
                    &hybrid_changed, retry_all, &mut report.shreds,
                ) {
                    if candidates.is_empty() { continue; }
                    let group_index = evaluated.len();
                    evaluated.push(group);
                    ranked.extend(candidates.into_iter().map(|candidate| RankedCandidate::new(group_index, candidate)));
                }
            }
            if !ready.is_empty() {
                let dispatch_started = Instant::now();
                let mut provisional = GroupsInSlot::new();
                for (slot, mut updates) in ready {
                    if slot < last_closed.saturating_sub(MAX_BUFFERED_SLOTS) { continue; }
                    report.market_batch.retain_fresh_updates(&mut updates, Instant::now(), quote_admission.max_age);
                    if updates.is_empty() { continue; }
                    let (groups, coalesced) = collect_groups(updates, &by_account);
                    report.market_batch.coalesced_provisional_groups += coalesced;
                    let pending = pending.entry(slot).or_default();
                    for latest in groups.into_values() {
                        merge_group(pending, latest.clone());
                        if slot > last_closed {
                            report.market_batch.coalesced_provisional_groups += u64::from(merge_group(&mut provisional, latest));
                        }
                    }
                }
                let mut provisional: Vec<_> = provisional.into_values().collect();
                provisional.sort_unstable_by_key(|group| std::cmp::Reverse(group.update.trigger_order()));
                let held = tracker.held_funding()?.wsol_lamports;
                for PendingGroup { work: group, update, exclusive_trigger: trigger } in provisional {
                    let group_started = Instant::now();
                    report.market_batch.provisional_wait_after_dequeue.record(group_started.saturating_duration_since(update.dequeued_at));
                    if report.market_batch.skip_stale(&update, QuoteSource::Provisional, group_started, quote_admission.max_age) {
                        continue;
                    }
                    let event = &update.event;
                    let Some(frame) = update.frame() else { continue };
                    let point = frame_point(frame, event);
                    let bank = match cache.build_market_route(&group.watch, &group.rolling_pages, &point, false) {
                        Ok(bank) => bank,
                        Err(error) => {
                            report.groups_without_stream_snapshot += 1;
                            count_snapshot_failure(&mut report.stream_snapshot_rejections, &error);
                            continue;
                        }
                    };
                    if group.oracle_snapshot_blocked(&bank, QuoteSource::Provisional,
                        &mut report.route(group.pools.len()).oracle_snapshot_groups_blocked) {
                        continue;
                    }
                    let available = available_wsol(&bank, wsol, probe, held);
                    if available >= settings.optimizer.min_amount_in
                        && let Some(route) = group.routes.first()
                        && let Err(error) = check_provisional_amm_vaults(&bank, route)
                    {
                        report.route(group.pools.len()).provisional_vault_blocked += group.routes.len() as u64;
                        if vault_block_samples < 8 {
                            vault_block_samples += 1;
                            json_log(json!({"stage":"PROVISIONAL_VAULT_BLOCKED","slot":frame.slot,
                                "trigger":frame.address.to_string(),"route_kind":route_kind(group.pools.len()),"reason":error.to_string()}));
                        }
                        continue;
                    }
                    let filter = request_live.then_some((&mut bridge_filter, BridgeLane::Provisional, trigger));
                    let (evaluation, filtered) = match evaluate_market_group(frame, &bank, &group, &settings.optimizer, available, filter, quote_admission) {
                        Ok(result) => result,
                        Err(hot_path::HotPathError::StaleFrame) => {
                            report.market_batch.skip_stale(&update, QuoteSource::Provisional, Instant::now(), quote_admission.max_age);
                            continue;
                        }
                        Err(_) => {
                            report.quote_frame_rejected += 1;
                            continue;
                        }
                    };
                    let evaluated_at = Instant::now();
                    if evaluation.routes_considered != 0 {
                        report.timing.grpc_provisional_frame_to_quote.record(evaluated_at.saturating_duration_since(frame.received_at));
                    }
                    let stats = report.route(group.pools.len());
                    stats.evaluated += evaluation.routes_considered as u64;
                    stats.spot_rejected += evaluation.spot_rejected as u64;
                    stats.quote_unavailable += evaluation.quote_unavailable as u64;
                    stats.fee_rejected += evaluation.fee_rejected as u64;
                    stats.gross_rejected += evaluation.gross_rejected as u64;
                    stats.gross_above_cap += evaluation.gross_above_cap as u64;
                    stats.provisional_positive += evaluation.candidates.len() as u64;
                    stats.provisional_bridge_filtered += filtered;
                    if !request_live || stream_started.is_none() || frame.slot <= last_closed
                        || evaluation.candidates.is_empty() {
                        continue;
                    }
                    if !cache.has_provisional_parent(&point) {
                        stats.provisional_parent_unproven += evaluation.candidates.len() as u64;
                        continue;
                    }
                    claims.advance(frame.slot);
                    let group_index = evaluated.len();
                    evaluated.push(EvaluatedGroup {
                        work: group.clone(), trigger: QuoteTrigger::Grpc(update.clone()), bank: Some(Arc::new(bank)), ready: None,
                        timing: PacketTiming {
                            frame_queue_us: update.dequeued_at.saturating_duration_since(frame.received_at).as_micros(),
                            coalesced_first_to_last_us: update.coalesced_span().as_micros(),
                            frame_to_processed_us: None,
                            processed_queue_us: None,
                            settled_group_eval_us: None,
                            provisional_group_eval_us: Some(evaluated_at.saturating_duration_since(group_started).as_micros()),
                            shred_group_eval_us: None,
                            processed_to_ranked_us: None,
                        },
                        source: QuoteSource::Provisional,
                    });
                    ranked.extend(evaluation.candidates.into_iter().map(|candidate| RankedCandidate::new(group_index, candidate)));
                }
                report.timing.provisional_dispatch.record(dispatch_started.elapsed());
            }
            for ClosedSlot { slot, received_at: processed_at, dequeued_at, groups } in closed {
                if request_live && stream_started.is_none() {
                    continue;
                }
                claims.advance(slot);
                let processed_queue = dequeued_at.saturating_duration_since(processed_at);
                report.timing.processed_queue.record(processed_queue);
                if groups.is_empty() { continue; }
                settled_dequeued_at = Some(settled_dequeued_at.map_or(dequeued_at, |previous: Instant| previous.min(dequeued_at)));
                let held = tracker.held_funding()?.wsol_lamports;
                for PendingGroup { work, update, exclusive_trigger } in groups.into_values() {
                    let group_started = Instant::now();
                    if let Some(duration) = processed_at.checked_duration_since(update.market_received_at) {
                        report.timing.frame_to_processed.record(duration);
                    }
                    if report.market_batch.skip_stale(&update, QuoteSource::Settled, group_started, quote_admission.max_age) {
                        report.settled_frame_expired += 1;
                        continue;
                    }
                    let Some(frame) = update.frame() else { continue };
                    let point = frame_point(frame, &update.event);
                    let bank = match cache.build_market_route(&work.watch, &work.rolling_pages, &point, true) {
                        Ok(bank) => bank,
                        Err(error) => {
                            report.settled_groups_without_stream_snapshot += 1;
                            count_snapshot_failure(&mut report.settled_snapshot_rejections, &error);
                            continue;
                        }
                    };
                    if work.oracle_snapshot_blocked(&bank, QuoteSource::Settled,
                        &mut report.route(work.pools.len()).oracle_snapshot_groups_blocked) {
                        continue;
                    }
                    let available = available_wsol(&bank, wsol, probe, held);
                    let filter = request_live.then_some((&mut bridge_filter, BridgeLane::Settled, exclusive_trigger));
                    let (evaluation, filtered) = match evaluate_market_group(frame, &bank, &work, &settings.optimizer, available, filter, quote_admission) {
                        Ok(result) => result,
                        Err(hot_path::HotPathError::StaleFrame) => {
                            report.market_batch.skip_stale(&update, QuoteSource::Settled, Instant::now(), quote_admission.max_age);
                            report.settled_frame_expired += 1;
                            continue;
                        }
                        Err(_) => {
                            report.quote_frame_rejected += 1;
                            continue;
                        }
                    };
                    let evaluated_at = Instant::now();
                    let quote_elapsed = evaluated_at.saturating_duration_since(group_started);
                    if evaluation.routes_considered != 0 {
                        report.timing.grpc_settled_frame_to_quote.record(evaluated_at.saturating_duration_since(frame.received_at));
                    }
                    let length = work.pools.len();
                    let stats = report.route(length);
                    stats.settled_evaluated += evaluation.routes_considered as u64;
                    stats.gross_rejected += evaluation.gross_rejected as u64;
                    stats.gross_above_cap += evaluation.gross_above_cap as u64;
                    stats.positive += evaluation.candidates.len() as u64;
                    stats.settled_bridge_filtered += filtered;
                    if evaluation.candidates.is_empty() { continue; }
                    let group = evaluated.len();
                    if probe {
                        for candidate in &evaluation.candidates {
                            json_log(json!({"stage":"PROBE_POSITIVE","slot":frame.slot,"pools":candidate.route.legs().iter().map(|leg|leg.pool.to_string()).collect::<Vec<_>>(),
                                "route_kind":route_kind(length),"input_lamports":candidate.quote.amount_in,"gross_lamports":candidate.quote.gross_profit(),"net_lamports":candidate.economics.net_lamports}));
                        }
                    }
                    let timing = PacketTiming {
                        frame_queue_us: update.dequeued_at.saturating_duration_since(frame.received_at).as_micros(),
                        coalesced_first_to_last_us: update.coalesced_span().as_micros(),
                        frame_to_processed_us: processed_at.checked_duration_since(frame.received_at).map(|d| d.as_micros()),
                        processed_queue_us: Some(processed_queue.as_micros()),
                        settled_group_eval_us: Some(quote_elapsed.as_micros()),
                        provisional_group_eval_us: None,
                        shred_group_eval_us: None,
                        processed_to_ranked_us: None,
                    };
                    evaluated.push(EvaluatedGroup { work, trigger: QuoteTrigger::Grpc(update), bank: Some(Arc::new(bank)), ready: None, timing, source: QuoteSource::Settled });
                    ranked.extend(evaluation.candidates.into_iter().map(|candidate| RankedCandidate::new(group, candidate)));
                }
            }
            // Rank all candidates available in this dispatch before taking the
            // shared per-slot target claim. Provisional sends keep that claim
            // even if transport cannot establish the outcome.
            ranked.sort_unstable_by(|a, b| crate::strategy::compare(&a.candidate, &b.candidate));
            let ranked_elapsed = settled_dequeued_at.map(|dequeued| {
                let elapsed = dequeued.elapsed();
                report.timing.settled_ranking.record(elapsed);
                elapsed.as_micros()
            });
            for RankedCandidate { group, target, candidate } in ranked {
                let length = candidate.route.legs().len();
                if !crate::strategy::admits(&candidate) {
                    report.route(length).strategy_rejected += 1;
                    continue;
                }
                let group = &mut evaluated[group];
                let Some(frame) = group.trigger.frame() else { continue };
                let shred_identity = group.trigger.shred_identity();
                if group.source == QuoteSource::Shredstream
                    && shred_identity.is_none_or(|identity| identity.bank_state != shred_hybrid::BANK_STATE)
                {
                    continue;
                }
                let slot = shred_identity.map_or(frame.slot, |identity| identity.slot);
                if !claims.available(slot, target) {
                    report.route(length).duplicate_target_rejected += 1;
                    continue;
                }
                let source = group.source;
                let max_hot_path = if shred_identity.is_some() {
                    shred_max_age
                } else {
                    settings.sender.max_hot_path
                };
                let first_route_event_at = group.trigger.first_route_event_at();
                let frame_queue_us = group.timing.frame_queue_us;
                let window = PostWindow::new(
                    deadline.min(frame.received_at + MAX_FRAME_AGE),
                    builder::HotPathDeadline::new(frame.received_at, max_hot_path),
                );
                let before_sign = || {
                    if settings.dry_run {
                        return true;
                    }
                    let now = Instant::now();
                    match window.check(now) {
                        Ok(()) => true,
                        Err(error) => {
                            if let SenderError::StaleHotPath { elapsed } = error {
                                json_log(json!({"stage":"STALE_HOT_PATH_REJECTED","phase":"pre_sign",
                                    "slot":slot,"target_mint":target.to_string(),"quote_source":source,
                                    "route_kind":route_kind(length),"frame_queue_us":frame_queue_us,
                                    "elapsed_since_frame_ms":elapsed.as_secs_f64()*1000.0,
                                    "elapsed_since_first_route_event_ms":now.saturating_duration_since(first_route_event_at).as_secs_f64()*1000.0,
                                    "max_hot_path_ms":max_hot_path.as_secs_f64()*1000.0}));
                            }
                            false
                        }
                    }
                };
                if !before_sign() {
                    continue;
                }
                let archive_permit = match archive.as_ref().map(PostQuoteArchive::try_reserve).transpose() {
                    Ok(permit) => permit,
                    Err(error) => {
                        if matches!(error, PostQuoteArchiveError::Full) {
                            tracker.halt_on_channel_overflow("post_quote_archive")?;
                        } else {
                            accepting.store(false, Ordering::Release);
                        }
                        json_log(json!({"stage":"POST_QUOTE_ARCHIVE_BLOCKED","slot":slot,
                            "target_mint":target.to_string(),"reason":error.to_string()}));
                        continue;
                    }
                };
                let Some(hash) = current_hash(hash_rx.borrow().as_ref(), slot, hash_max_age) else {
                    report.route(length).build_rejected += 1;
                    json_log(json!({"stage":"PACKET_BLOCKED","slot":slot,"reason":"BLOCKHASH_NOT_FRESH","quote_source":source}));
                    continue;
                };
                if let Some(bank) = group.bank.take() {
                    match prepare_bank(bank, group.work.clone(), wallet, source) {
                        Ok(ready) => group.ready = Some(ready),
                        Err(error) => {
                            report.route(length).build_rejected += 1;
                            log_packet_block(slot, source, error.as_ref(), error.downcast_ref::<PacketAccountBlock>());
                        }
                    }
                }
                let Some(ready) = group.ready.as_ref() else { continue };
                if let Err(block) = check_traversed(&ready.bank, &candidate) {
                    report.route(length).build_rejected += 1;
                    log_packet_block(slot, source, &block, Some(&block));
                    continue;
                }
                let cost = tracker::FundingCost {
                    amount_in_lamports: candidate.quote.amount_in,
                    network_fee_lamports: candidate.economics.network_fee_lamports,
                    tip_lamports: candidate.economics.tip_lamports,
                };
                let funding = tracker::WalletFunding {
                    wsol_lamports: ready.wsol_balance,
                    native_lamports: ready.native_balance,
                    native_reserve_lamports: settings.native_reserve_lamports,
                    observed_slot: ready.bank.slot(),
                };
                let mut transit_mints = [Pubkey::default(); 2];
                for (mint, leg) in transit_mints.iter_mut().zip(&candidate.route.legs()[..length - 1]) {
                    *mint = leg.mint_out;
                }
                let reservation = match tracker.try_reserve_with_transit(
                    &ready.work.pools, &transit_mints[..length - 1], funding, cost,
                ) {
                    Ok(reservation) => reservation,
                    Err(tracker::TrackerError::TransitMintInFlight(_) | tracker::TrackerError::TransitMintNeedsRecheck(_)) => {
                        report.transit_lock_blocked += 1;
                        continue;
                    }
                    Err(_) => {
                        report.funding_blocked += 1;
                        continue;
                    }
                };
                let mut timing = group.timing;
                timing.processed_to_ranked_us = ranked_elapsed;
                let priority_micro_lamports = settings.optimizer.fees.priority_micro_lamports;
                let signing = SigningContext {
                    signer: &signer, blockhash: hash, lookup_tables: &ready.lookup,
                    priority_micro_lamports,
                    tip_account: sender_provider.select_tip_account(),
                };
                if !before_sign() {
                    continue;
                }
                let result = if settings.dry_run {
                    let max_age = if shred_identity.is_some() { max_hot_path } else { MAX_FRAME_AGE };
                    hot_path::sign_with_cpi(frame, &ready.bank, &candidate, signing, max_age, cpi_program)
                } else {
                    hot_path::prepare_signed(frame, &ready.bank, &candidate, signing, cpi_program)
                        .map_err(hot_path::HotPathError::Build)
                };
                let prepared = match result {
                    Ok(packet) => packet,
                    Err(error) => {
                        report.route(length).build_rejected += 1;
                        if matches!(error, hot_path::HotPathError::Build(builder::BuildError::NonemptyTransitAccount { .. })) {
                            report.nonempty_transit_blocked += 1;
                        }
                        let block = builder_account_block(&error, ready, &candidate);
                        log_packet_block(slot, source, &error, block.as_ref());
                        continue;
                    }
                };
                if source == QuoteSource::Provisional {
                    report.route(length).provisional_signed += 1;
                }
                if source == QuoteSource::Shredstream {
                    report.shreds.signed += 1;
                }
                claims.claim(slot, target);
                let signature = prepared.packet.signature;
                let (base_slot, write_version, received_at) = (frame.slot, frame.write_version, frame.received_at);
                let net = candidate.economics.net_lamports;
                let tip = candidate.economics.tip_lamports;
                let amount_in = candidate.quote.amount_in;
                let gross_profit = candidate.quote.gross_profit();
                if settings.dry_run {
                    let SendReceipt::DryRun { .. } = sender.send(&prepared.packet.wire, signature, tip).await? else { return Err("dry-run mode invariant failed".into()); };
                    dry_signed += 1;
                    report.route(candidate.route.legs().len()).signed += 1;
                    reservation.finish_dry_run()?;
                    if probe {
                        json_log(json!({"stage":"PROBE_PACKET","slot":slot,"route_kind":route_kind(candidate.route.legs().len()),
                            "gross_lamports":candidate.quote.gross_profit(),"wire_bytes":prepared.packet.wire.len(),
                            "signature":signature.to_string(),"target_mint":target.to_string(),"quote_source":source,
                            "shred_slot":shred_identity.map(|identity| identity.slot),"base_slot":base_slot,
                            "total_hot_path_ms":prepared.total_hot_path.as_secs_f64()*1000.0}));
                    }
                    log_signed(&prepared, slot, write_version, net, tip, target, timing);
                } else {
                    let shred_admission = shred_identity.map(|_| {
                        let route_keys = ready.required_accounts.iter()
                            .chain(candidate.quote.legs.iter().flat_map(|leg| &leg.traversed))
                            .chain(&prepared.packet.route_accounts)
                            .chain(group.trigger.shred_effect_keys())
                            .copied()
                            .chain([wallet.payer]);
                        shred_hybrid.admit(&ready.bank, route_keys)
                    });
                    let dual_delivery = source.uses_triton_rpc(parallel_triton_rpc);
                    let archive_permit = archive_permit.expect("live mode opens a quote archive");
                    let transit_haircut_bps = candidate.quote.transit_haircut_bps;
                    let final_min_out_lamports = candidate.economics.final_min_out;
                    let min_wsol_gain = cpi_program.map(|_| final_min_out_lamports - amount_in);
                    let leg_amounts: Vec<_> = candidate.quote.legs.iter()
                        .map(|leg| [leg.amount_in, leg.amount_out])
                        .collect();
                    let economics = candidate.economics;
                    let snapshot = PostQuoteSnapshot {
                        bank: Arc::clone(&ready.bank),
                        shred_route_watch: (source == QuoteSource::Shredstream).then(|| ready.work.watch.clone()),
                        candidate,
                        frame_address: frame.address,
                        frame_slot: base_slot,
                        write_version,
                        quote_source: match source {
                            QuoteSource::Provisional => "provisional",
                            QuoteSource::Settled => "settled",
                            QuoteSource::Shredstream => "shredstream",
                        },
                        shred_origin: shred_identity.map(|identity| (identity.slot, identity.signature, identity.bank_state)),
                        signature,
                    };
                    let sender = sender.clone();
                    let tracker = tracker.clone();
                    let rpc = rpc.clone();
                    let accepting = accepting.clone();
                    let admission_epoch = admission_epoch.clone();
                    let packet_epoch = admission_epoch.load(Ordering::Acquire);
                    submissions.spawn(async move {
                        let mut attempted = None;
                        let mut declined = None;
                        let admission_open = |now| {
                            window.check(now)?;
                            if !accepting.load(Ordering::Acquire)
                                || admission_epoch.load(Ordering::Acquire) != packet_epoch
                                || shred_admission.as_ref().is_some_and(|allowed| !allowed.load(Ordering::Acquire))
                            {
                                return Err(SenderError::AdmissionBlocked);
                            }
                            Ok(())
                        };
                        let before_post = |permit: Option<&mut TradePermit>| {
                            let archive_error = if archive_permit.is_healthy() {
                                snapshot.validate().err().map(|error| error.to_string())
                            } else {
                                Some("post-quote archive is unavailable".into())
                            };
                            if let Some(error) = archive_error {
                                accepting.store(false, Ordering::Release);
                                json_log(json!({"stage":"POST_QUOTE_ARCHIVE_BLOCKED","slot":slot,
                                    "signature":signature.to_string(),"reason":error}));
                                return Err(SenderError::AdmissionBlocked);
                            }
                            let mut use_triton = false;
                            let post_started = reservation.commit_with_post_timing_if(signature, hash, slot, received_at, || {
                                let now = Instant::now();
                                admission_open(now)?;
                                if let Some(permit) = permit {
                                    use_triton = try_start_triton_pair(permit, now)?;
                                    let now = Instant::now();
                                    admission_open(now)?;
                                    return Ok(now);
                                }
                                Ok(now)
                            }).map_err(|error| {
                                declined = Some(error);
                                SenderError::AdmissionBlocked
                            })??;
                            archive_permit.enqueue(snapshot);
                            attempted = Some(post_started);
                            Ok((post_started, use_triton))
                        };
                        let (primary, secondary, triton_post) = if dual_delivery {
                            match sender.send_dual_with_post_hook(
                                &rpc, &prepared.packet.wire, signature, tip, window,
                                before_post,
                            ).await {
                                Ok(DualSendReceipt::Submitted { jito, triton, post_started }) => {
                                    let triton_post = triton.as_ref().map(|_| post_started);
                                    (jito, triton, triton_post)
                                }
                                Ok(DualSendReceipt::DryRun { .. }) => unreachable!("live mode invariant"),
                                Err(error) => (Err(error), None, None),
                            }
                        } else {
                            let receipt = sender.send_with_post_hook(
                                &prepared.packet.wire, signature, tip,
                                || before_post(None).map(|(post_started, _)| post_started),
                            ).await;
                            (receipt, None, None)
                        };
                        log_signed(&prepared, slot, write_version, net, tip, target, timing);
                        if let Some(post_started) = attempted {
                            let batch_age_ms = post_started.saturating_duration_since(received_at).as_secs_f64()*1000.0;
                            json_log(json!({"stage":"POST","signature":signature.to_string(),
                                "slot":slot, "quote_source":source,"route_kind":route_kind(length),
                                "target_mint":target.to_string(),"amount_in":amount_in,"gross_profit":gross_profit,
                                "transit_haircut_bps":transit_haircut_bps,"leg_amounts_in_out":leg_amounts,
                                "final_min_out_lamports":final_min_out_lamports,
                                "cpi_router_program":cpi_program.map(|program|program.to_string()),"min_wsol_gain":min_wsol_gain,
                                "requested_compute_unit_limit":economics.compute_unit_limit,
                                "network_fee_lamports":economics.network_fee_lamports,
                                "priority_micro_lamports":priority_micro_lamports,
                                "priority_fee_lamports":economics.priority_fee_lamports,
                                "tip_lamports":tip,"wire_bytes":prepared.packet.wire.len(),
                                "blockhash_context_slot":hash.context_slot,"last_valid_block_height":hash.last_valid_block_height,
                                "sign_to_post_us":post_started.saturating_duration_since(prepared.signed_at).as_micros(),
                                "frame_to_post_ms":batch_age_ms,"batch_to_post_ms":batch_age_ms,
                                "udp_recv_to_post_ms":shred_identity.map(|_| batch_age_ms),
                                "shred_slot":shred_identity.map(|identity| identity.slot),"base_slot":base_slot,
                                "shred_bank_state":shred_identity.map(|identity| identity.bank_state),
                                "trigger_signature":shred_identity.map(|identity| identity.signature.to_string()),
                                "first_route_event_to_post_ms":post_started.saturating_duration_since(first_route_event_at).as_secs_f64()*1000.0}));
                            if dual_delivery && triton_post.is_none() {
                                json_log(json!({"stage":"TRITON_PACER_SKIPPED","signature":signature.to_string(),
                                    "slot":slot,"target_mint":target.to_string(),"phase":"triton_pacer",
                                    "reason":"TRITON_PACER_BUSY","gross_profit":gross_profit,
                                    "batch_to_post_ms":batch_age_ms,"max_hot_path_ms":max_hot_path.as_secs_f64()*1000.0}));
                            }
                        }
                        if let Some(post_started) = triton_post {
                            let batch_age_ms = post_started.saturating_duration_since(received_at).as_secs_f64()*1000.0;
                            json_log(json!({"stage":"POST_RPC","signature":signature.to_string(),
                                "provider":"triton_rpc","slot":slot,"quote_source":source,"base_slot":base_slot,
                                "shred_slot":shred_identity.map(|identity| identity.slot),
                                "shred_bank_state":shred_identity.map(|identity| identity.bank_state),
                                "trigger_signature":shred_identity.map(|identity| identity.signature.to_string()),
                                "udp_recv_to_post_ms":shred_identity.map(|_| batch_age_ms),
                                "requested_compute_unit_limit":economics.compute_unit_limit,
                                "priority_micro_lamports":priority_micro_lamports,
                                "priority_fee_lamports":economics.priority_fee_lamports,
                                "frame_to_post_ms":batch_age_ms,"batch_to_post_ms":batch_age_ms,
                                "first_route_event_to_post_ms":post_started.saturating_duration_since(first_route_event_at).as_secs_f64()*1000.0}));
                        }
                        let admission_error = declined.map(|error| error.to_string());
                        let shred_snapshot_revoked = shred_admission.as_ref().is_some_and(|allowed| !allowed.load(Ordering::Acquire));
                        let log_delivery = |result: Result<SendReceipt, SenderError>, provider, posted| match result {
                            Ok(SendReceipt::Acknowledged { post_started, acknowledged, bundle_id, .. }) => {
                                if let Err(error) = tracker.mark_ack(signature) { eprintln!("tracker ACK: {error}"); }
                                json_log(json!({"stage":"ACK","signature":signature.to_string(),
                                    "provider":provider,"bundle_id":bundle_id,
                                    "post_to_ack_us":acknowledged.saturating_duration_since(post_started).as_micros()}));
                            }
                            Err(SenderError::StaleHotPath { elapsed }) => {
                                json_log(json!({"stage":"STALE_HOT_PATH_REJECTED","phase":"before_post","signature":signature.to_string(),
                                    "slot":slot,"target_mint":target.to_string(),"provider":provider,
                                    "elapsed_since_frame_ms":elapsed.as_secs_f64()*1000.0,
                                    "elapsed_since_first_route_event_ms":(elapsed+received_at.saturating_duration_since(first_route_event_at)).as_secs_f64()*1000.0,
                                    "max_hot_path_ms":max_hot_path.as_secs_f64()*1000.0}));
                            }
                            Err(error) => json_log(json!({"stage":if posted { "SEND_RESULT_UNKNOWN" } else { "POST_BLOCKED" },
                                "signature":signature.to_string(),"provider":provider,"error":error.to_string(),"admission":admission_error,
                                "shred_snapshot_revoked":!posted && shred_snapshot_revoked})),
                            Ok(SendReceipt::DryRun { .. }) => unreachable!("live mode invariant"),
                        };
                        let primary_label = if dual_delivery && attempted.is_none() { json!("paired") } else { json!(sender_provider) };
                        log_delivery(primary, primary_label, attempted.is_some());
                        if let Some(secondary) = secondary {
                            log_delivery(secondary, json!("triton_rpc"), triton_post.is_some());
                        }
                    });
                }
            }
        }
        Ok(())
    }.await;
    accepting.store(false, Ordering::Release);
    workers.shutdown().await;
    let mut result = result;
    let mut submission_error = None;
    while let Some(join) = submissions.join_next().await {
        if let Err(error) = join {
            submission_error.get_or_insert(error);
        }
    }
    if let Some(error) = submission_error {
        result = result.and(Err(error.into()));
    }
    if let Some(archive) = archive {
        let started = Instant::now();
        let outcome = archive.shutdown().await;
        let (written, failed) = match &outcome {
            Ok(stats) => (Some(stats.written), Some(stats.failed)),
            Err(PostQuoteArchiveError::Write { written, count, .. }) => {
                (Some(*written), Some(*count))
            }
            Err(_) => (None, None),
        };
        json_log(
            json!({"stage":"POST_QUOTE_ARCHIVE_DRAINED","duration_ms":started.elapsed().as_secs_f64()*1000.0,
            "ok":outcome.is_ok(),"written":written,"failed":failed,
            "error":outcome.as_ref().err().map(ToString::to_string)}),
        );
        if let Err(error) = outcome {
            if result.is_ok() {
                reason = "QUOTE_SNAPSHOT_ARCHIVE_ERROR";
            }
            result = result.and(Err(error.into()));
        }
    }
    if let Some(settlement) = settlement {
        let drain_deadline = tokio::time::sleep(MAX_SETTLEMENT_DRAIN);
        tokio::pin!(drain_deadline);
        while tracker.pollable_count()? != 0 && !settlement.is_finished() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(400)) => {},
                _ = &mut drain_deadline => break,
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        settlement.abort();
        let _ = settlement.await;
        tracker.note_unresolved_at_shutdown()?;
    }
    reads.shutdown().await;
    stream_worker.shutdown().await;
    if let Some(observer) = shred_observer {
        match observer.finish().await {
            Ok(report) => json_log(json!({"stage":"UDP_SHREDS_STOPPED","report":report})),
            Err(error) => {
                json_log(json!({"stage":"UDP_SHREDS_ERROR","error":error.to_string()}));
                result = result.and(Err(error.into()));
            }
        }
    }
    let stream_clock = cache.latest_clock();
    json_log(
        json!({"stage":"ENGINE_STOPPED","dry_run":settings.dry_run,"dry_signed":dry_signed,
        "reason":if result.is_err() && reason == "DEADLINE" { "ENGINE_ERROR" } else {reason},
        "fee_budget":if request_live { serde_json::to_value(tracker.fee_budget()?)? } else { serde_json::Value::Null },
        "window_stop":if request_live { serde_json::to_value(&*window_stop.borrow())? } else { serde_json::Value::Null },
        "mean_frame_to_post_ms":tracker.mean_frame_to_post_ms()?,
        "unresolved":tracker.pending_count()?,"trades":tracker.counters()?,"stats":report,"stream":metrics.snapshot(),"market_rpc":market_rpc,
        "rpc_requests_started":rpc.requests_started(),"rpc_429_count":rpc.rate_limit_hits(),
        "clock_slot":stream_clock.map(|clock| clock.slot),"clock_unix_timestamp":stream_clock.map(|clock| clock.unix_timestamp)}),
    );
    if probe {
        json_log(
            json!({"stage":"PROBE_FINISHED","reason":if result.is_err() && reason == "DEADLINE" { "ENGINE_ERROR" } else {reason},
            "live_seconds":stream_started.map(|t|t.elapsed().as_secs_f64()),"stats":report,"stream":metrics.snapshot(),"post":0,
            "market_rpc":market_rpc,"rpc_requests_started":rpc.requests_started()}),
        );
    }
    result
}

fn route_kind(length: usize) -> &'static str {
    if length == 2 {
        "two_pool"
    } else {
        "three_pool"
    }
}

fn log_signed(
    prepared: &hot_path::PreparedPacket,
    slot: u64,
    write_version: u64,
    net: u64,
    tip: u64,
    target: Pubkey,
    timing: PacketTiming,
) {
    json_log(
        json!({"stage":"SIGNED","signature":prepared.packet.signature.to_string(),"slot":slot,"write_version":write_version,
        "wire_bytes":prepared.packet.wire.len(), "predicted_net":net, "tip_lamports":tip,
        "target_mint":target.to_string(),"timing":timing,
        "requested_compute_unit_limit":prepared.packet.requested_compute_unit_limit,
        "grpc_recv_to_build_us":prepared.grpc_recv_to_build.as_micros(), "build_us":prepared.packet.build_duration.as_micros(),
        "sign_and_encode_us":prepared.packet.sign_duration.as_micros(), "total_hot_path_ms":prepared.total_hot_path.as_secs_f64()*1000.0}),
    );
}


