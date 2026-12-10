//! Trade admission and read-only settlement. No read is awaited on the path from
//! the market frame to an attempted POST.
//! https://solana.com/developers/docs/rpc/http/getsignaturestatuses
//! https://solana.com/developers/docs/rpc/http/gettransaction

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use solana_signature::Signature;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::{
    network::{NetworkError, rpc::Rpc},
    router::fees::network_fees,
    state::{BlockhashState, Pubkey},
};

pub const MAX_IN_FLIGHT: usize = 3;
pub const PAIR_COOLDOWN: Duration = Duration::from_millis(800);
pub const STATUS_POLL_PERIOD: Duration = Duration::from_secs(2);
pub const STATUS_WINDOW: Duration = Duration::from_secs(25);
const TRACKER_RPC_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalletFunding {
    pub observed_slot: u64,
    pub wsol_lamports: u64,
    pub native_lamports: u64,
    pub native_reserve_lamports: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingCost {
    pub amount_in_lamports: u64,
    pub network_fee_lamports: u64,
    pub tip_lamports: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldFunding {
    pub wsol_lamports: u64,
    pub native_lamports: u64,
}

#[derive(Debug, Error)]
pub enum TrackerError {
    #[error("invalid tracker limits")]
    InvalidLimits,
    #[error("route requires two or three distinct pools")]
    InvalidPools,
    #[error("maximum in-flight transactions already reserved")]
    Capacity,
    #[error("route is building or within cooldown")]
    Cooldown,
    #[error("intermediate mint list does not match the route")]
    InvalidTransitMints,
    #[error("intermediate mint {0} is already reserved by another attempt")]
    TransitMintInFlight(Pubkey),
    #[error("intermediate mint {0} needs a new session balance check after a successful trade")]
    TransitMintNeedsRecheck(Pubkey),
    #[error("WSOL or native SOL available for reservations is insufficient")]
    InsufficientFunding,
    #[error("wallet snapshot must be newer than the last paid settlement")]
    StaleFunding,
    #[error("trade input exceeds the configured maximum")]
    TradeInputLimit,
    #[error("revert fee budget cannot cover the reserved network fee")]
    RevertFeeBudgetExceeded,
    #[error("revert fee budget stopped new submissions: {0:?}")]
    RevertFeeBudgetHalted(FeeBudgetHaltReason),
    #[error("window stopped new submissions: {0:?}")]
    WindowHalted(WindowStopReason),
    #[error("signature has already been committed")]
    DuplicateSignature,
    #[error("invalid transaction signature or lifetime")]
    InvalidAttempt,
    #[error("tracker lock poisoned")]
    Poisoned,
    #[error("arithmetic overflow")]
    Arithmetic,
    #[error(transparent)]
    Network(#[from] NetworkError),
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum RouteKey {
    Two([Pubkey; 2]),
    Three([Pubkey; 3]),
}

fn route_key(pools: &[Pubkey]) -> Result<RouteKey, TrackerError> {
    match pools {
        [a, b] if a != b => {
            let mut keys = [*a, *b];
            keys.sort_unstable();
            Ok(RouteKey::Two(keys))
        }
        [a, b, c] if a != b && a != c && b != c => {
            let mut keys = [*a, *b, *c];
            keys.sort_unstable();
            Ok(RouteKey::Three(keys))
        }
        _ => Err(TrackerError::InvalidPools),
    }
}

#[derive(Clone, Debug)]
struct FinalizedInclusion {
    slot: u64,
    status_error: Option<Value>,
}

#[derive(Clone, Debug)]
struct PendingAttempt {
    signature: Signature,
    status_floor_slot: u64,
    submitted_slot: u64,
    last_valid_block_height: u64,
    diagnostic_at: Instant,
    acknowledged: bool,
    observed_inclusion_slot: Option<u64>,
    checked_confirmed_error_slot: Option<u64>,
    inclusion: Option<FinalizedInclusion>,
    diagnostic_reported: bool,
    shutdown_reported: bool,
}

struct Attempt {
    route: RouteKey,
    transit_mints: [Option<Pubkey>; 2],
    funding: HeldFunding,
    network_fee_lamports: u64,
    pending: Option<PendingAttempt>,
    _permit: OwnedSemaphorePermit,
}

#[derive(Default)]
struct TrackerState {
    next_id: u64,
    attempts: HashMap<u64, Attempt>,
    by_signature: HashMap<Signature, u64>,
    used_signatures: HashSet<Signature>,
    transit_mints_needing_recheck: HashSet<Pubkey>,
    cooldowns: HashMap<RouteKey, Instant>,
    held: HeldFunding,
    paid_slot: Option<u64>,
    counters: TradeCounters,
    fee_budget: FeeBudget,
    post_latency_nanos: u128,
    finalized_history_supported: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct TradeCounters {
    /// Commits at the transport admission point, including uncertain HTTP outcomes.
    pub attempts: u64,
    /// Both successful and reverted finalized transactions are landed.
    pub landed: u64,
    pub reverted: u64,
    pub expired: u64,
    pub unknown_after_window: u64,
    pub unresolved: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FeeBudgetHaltReason {
    Exhausted,
    FeeAboveReservation,
    AccountingOverflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FinalizedFailureClass {
    MissingAccount,
    ComputeLimitExceeded,
    InstructionAbi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WindowStopReason {
    NetworkFeeBudget(FeeBudgetHaltReason),
    StructuralFailure(FinalizedFailureClass),
    MeanFrameToPostExceeded,
    ChannelOverflow(&'static str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FeeBudget {
    pub max_revert_loss_lamports: u64,
    pub minimum_network_fee_lamports: u64,
    pub reverted_fee_lamports: u64,
    pub finalized_fee_lamports: u64,
    pub reserved_fee_lamports: u64,
    pub halted: bool,
    pub halt_reason: Option<FeeBudgetHaltReason>,
}

impl FeeBudget {
    fn halt(&mut self, reason: FeeBudgetHaltReason) {
        self.halted = true;
        self.halt_reason.get_or_insert(reason);
    }

    fn record_finalized(&mut self, fee: u64, reserved: u64, reverted: bool) {
        self.record_fee(fee, reserved, reverted);
        self.halt_if_exhausted(self.reverted_fee_lamports);
    }

    fn record_fee(&mut self, fee: u64, reserved: u64, reverted: bool) {
        if fee > reserved {
            self.halt(FeeBudgetHaltReason::FeeAboveReservation);
        }
        let reverted_fee = if reverted { fee } else { 0 };
        let finalized_total = self.finalized_fee_lamports.checked_add(fee);
        let reverted_total = self.reverted_fee_lamports.checked_add(reverted_fee);
        if finalized_total.is_none() || reverted_total.is_none() {
            self.halt(FeeBudgetHaltReason::AccountingOverflow);
        }
        self.finalized_fee_lamports = finalized_total.unwrap_or(u64::MAX);
        self.reverted_fee_lamports = reverted_total.unwrap_or(u64::MAX);
    }

    fn halt_if_exhausted(&mut self, paid: u64) {
        let remaining = self.max_revert_loss_lamports.saturating_sub(paid);
        if remaining < self.minimum_network_fee_lamports.max(1) {
            self.halt(FeeBudgetHaltReason::Exhausted);
        }
    }
}

struct Inner {
    state: Mutex<TrackerState>,
    in_flight: Arc<Semaphore>,
    pair_cooldown: Duration,
    max_trade_input_lamports: u64,
    max_mean_frame_to_post: Option<Duration>,
    window_stop: watch::Sender<Option<WindowStopReason>>,
}

impl Inner {
    fn lock(&self) -> Result<MutexGuard<'_, TrackerState>, TrackerError> {
        self.state.lock().map_err(|_| TrackerError::Poisoned)
    }

    // Called with the tracker state lock held so reservations and transport
    // commits see the same stop decision.
    fn stop_window(&self, reason: WindowStopReason) {
        self.window_stop.send_if_modified(|stop| {
            if stop.is_some() {
                return false;
            }
            *stop = Some(reason);
            true
        });
    }
}

#[derive(Clone)]
pub struct Tracker {
    inner: Arc<Inner>,
}

/// A pre-signing reservation releases funds when dropped before commit. Commit
/// before calling Sender. After commit, cancellation and timeouts hold funds.
pub struct Reservation {
    inner: Arc<Inner>,
    id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalOutcome {
    Finalized {
        slot: u64,
        transaction_error: Value,
        fee_lamports: u64,
        failure_class: Option<FinalizedFailureClass>,
    },
    VerifiedExpired {
        proof: ExpiryProof,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpiryProof {
    fence: FinalizedFence,
    status_context_slot: u64,
    last_valid_block_height: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackOutcome {
    pub signature: Signature,
    pub acknowledged: bool,
    pub outcome: TerminalOutcome,
}

#[derive(Debug, Default)]
pub struct TrackerPoll {
    pub outcomes: Vec<TrackOutcome>,
    pub proof_errors: Vec<TrackerError>,
}

impl Tracker {
    pub fn new(max_in_flight: usize, pair_cooldown: Duration) -> Result<Self, TrackerError> {
        Self::with_budget(
            max_in_flight,
            pair_cooldown,
            u64::MAX,
            FeeBudget {
                max_revert_loss_lamports: u64::MAX,
                ..FeeBudget::default()
            },
        )
    }

    pub fn with_live_limits(
        max_in_flight: usize,
        pair_cooldown: Duration,
        max_trade_input_lamports: u64,
        max_revert_loss_lamports: u64,
    ) -> Result<Self, TrackerError> {
        Self::with_network_fee_limit(
            max_in_flight,
            pair_cooldown,
            max_trade_input_lamports,
            max_revert_loss_lamports,
            None,
        )
    }

    pub fn with_window_stop_limits(
        max_in_flight: usize,
        pair_cooldown: Duration,
        max_trade_input_lamports: u64,
        max_network_fee_lamports: u64,
        max_mean_frame_to_post: Duration,
    ) -> Result<Self, TrackerError> {
        if max_mean_frame_to_post.is_zero() {
            return Err(TrackerError::InvalidLimits);
        }
        Self::with_network_fee_limit(
            max_in_flight,
            pair_cooldown,
            max_trade_input_lamports,
            max_network_fee_lamports,
            Some(max_mean_frame_to_post),
        )
    }

    fn with_network_fee_limit(
        max_in_flight: usize,
        pair_cooldown: Duration,
        max_trade_input_lamports: u64,
        max_network_fee_lamports: u64,
        max_mean_frame_to_post: Option<Duration>,
    ) -> Result<Self, TrackerError> {
        let (_, minimum_network_fee_lamports) =
            network_fees(0, 0).map_err(|_| TrackerError::Arithmetic)?;
        Self::with_budget_and_window_stop(
            max_in_flight,
            pair_cooldown,
            max_trade_input_lamports,
            FeeBudget {
                max_revert_loss_lamports: max_network_fee_lamports,
                minimum_network_fee_lamports,
                ..FeeBudget::default()
            },
            max_mean_frame_to_post,
        )
    }

    fn with_budget(
        max_in_flight: usize,
        pair_cooldown: Duration,
        max_trade_input_lamports: u64,
        fee_budget: FeeBudget,
    ) -> Result<Self, TrackerError> {
        Self::with_budget_and_window_stop(
            max_in_flight,
            pair_cooldown,
            max_trade_input_lamports,
            fee_budget,
            None,
        )
    }

    fn with_budget_and_window_stop(
        max_in_flight: usize,
        pair_cooldown: Duration,
        max_trade_input_lamports: u64,
        fee_budget: FeeBudget,
        max_mean_frame_to_post: Option<Duration>,
    ) -> Result<Self, TrackerError> {
        if !(1..=MAX_IN_FLIGHT).contains(&max_in_flight)
            || pair_cooldown.is_zero()
            || max_trade_input_lamports == 0
            || fee_budget.max_revert_loss_lamports < fee_budget.minimum_network_fee_lamports.max(1)
        {
            return Err(TrackerError::InvalidLimits);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(TrackerState {
                    fee_budget,
                    ..TrackerState::default()
                }),
                in_flight: Arc::new(Semaphore::new(max_in_flight)),
                pair_cooldown,
                max_trade_input_lamports,
                max_mean_frame_to_post,
                window_stop: watch::channel(None).0,
            }),
        })
    }

    pub fn try_reserve(
        &self,
        pools: &[Pubkey],
        wallet: WalletFunding,
        cost: FundingCost,
    ) -> Result<Reservation, TrackerError> {
        self.reserve_at(pools, &[], wallet, cost, Instant::now())
    }

    /// Locks each intermediate ATA mint for this tracker's payer until the
    /// attempt is dropped before POST or reaches a verified terminal outcome.
    pub fn try_reserve_with_transit(
        &self,
        pools: &[Pubkey],
        transit_mints: &[Pubkey],
        wallet: WalletFunding,
        cost: FundingCost,
    ) -> Result<Reservation, TrackerError> {
        if transit_mints.is_empty() {
            return Err(TrackerError::InvalidTransitMints);
        }
        self.reserve_at(pools, transit_mints, wallet, cost, Instant::now())
    }

    fn reserve_at(
        &self,
        pools: &[Pubkey],
        transit_mints: &[Pubkey],
        wallet: WalletFunding,
        cost: FundingCost,
        now: Instant,
    ) -> Result<Reservation, TrackerError> {
        let route = route_key(pools)?;
        let transit_mints = match (route, transit_mints) {
            (_, []) => [None; 2],
            (RouteKey::Two(_), [mint]) => [Some(*mint), None],
            (RouteKey::Three(_), [first, second]) if first != second => {
                [Some(*first), Some(*second)]
            }
            _ => return Err(TrackerError::InvalidTransitMints),
        };
        if cost.amount_in_lamports == 0 || cost.network_fee_lamports == 0 || cost.tip_lamports == 0
        {
            return Err(TrackerError::InvalidAttempt);
        }
        if cost.amount_in_lamports > self.inner.max_trade_input_lamports {
            return Err(TrackerError::TradeInputLimit);
        }
        let native_cost = cost
            .network_fee_lamports
            .checked_add(cost.tip_lamports)
            .ok_or(TrackerError::Arithmetic)?;
        let mut state = self.inner.lock()?;
        if let Some(reason) = *self.inner.window_stop.borrow() {
            return Err(TrackerError::WindowHalted(reason));
        }
        if let Some(reason) = state.fee_budget.halt_reason {
            return Err(TrackerError::RevertFeeBudgetHalted(reason));
        }
        let budget = state.fee_budget;
        if cost.network_fee_lamports < budget.minimum_network_fee_lamports {
            return Err(TrackerError::InvalidAttempt);
        }
        let paid_network_fee = if self.inner.max_mean_frame_to_post.is_some() {
            budget.finalized_fee_lamports
        } else {
            budget.reverted_fee_lamports
        };
        let reserved_fee = budget
            .reserved_fee_lamports
            .checked_add(cost.network_fee_lamports)
            .filter(|&reserved| {
                reserved
                    <= budget
                        .max_revert_loss_lamports
                        .saturating_sub(paid_network_fee)
            })
            .ok_or(TrackerError::RevertFeeBudgetExceeded)?;
        if state
            .paid_slot
            .is_some_and(|slot| wallet.observed_slot <= slot)
        {
            return Err(TrackerError::StaleFunding);
        }
        state.cooldowns.retain(|_, started| {
            now.saturating_duration_since(*started) < self.inner.pair_cooldown
        });
        if state.cooldowns.contains_key(&route)
            || state
                .attempts
                .values()
                .any(|attempt| attempt.route == route && attempt.pending.is_none())
        {
            return Err(TrackerError::Cooldown);
        }
        for &mint in transit_mints.iter().flatten() {
            if state.transit_mints_needing_recheck.contains(&mint) {
                return Err(TrackerError::TransitMintNeedsRecheck(mint));
            }
            if state
                .attempts
                .values()
                .any(|attempt| attempt.transit_mints.contains(&Some(mint)))
            {
                return Err(TrackerError::TransitMintInFlight(mint));
            }
        }
        let wsol = state
            .held
            .wsol_lamports
            .checked_add(cost.amount_in_lamports)
            .ok_or(TrackerError::Arithmetic)?;
        let native = state
            .held
            .native_lamports
            .checked_add(native_cost)
            .ok_or(TrackerError::Arithmetic)?;
        let spendable_native = wallet
            .native_lamports
            .checked_sub(wallet.native_reserve_lamports)
            .ok_or(TrackerError::InsufficientFunding)?;
        if wsol > wallet.wsol_lamports || native > spendable_native {
            return Err(TrackerError::InsufficientFunding);
        }
        let permit = Arc::clone(&self.inner.in_flight)
            .try_acquire_owned()
            .map_err(|_| TrackerError::Capacity)?;
        let id = state.next_id;
        state.next_id = id.checked_add(1).ok_or(TrackerError::Arithmetic)?;
        state.held = HeldFunding {
            wsol_lamports: wsol,
            native_lamports: native,
        };
        state.fee_budget.reserved_fee_lamports = reserved_fee;
        state.attempts.insert(
            id,
            Attempt {
                route,
                transit_mints,
                funding: HeldFunding {
                    wsol_lamports: cost.amount_in_lamports,
                    native_lamports: native_cost,
                },
                network_fee_lamports: cost.network_fee_lamports,
                pending: None,
                _permit: permit,
            },
        );
        Ok(Reservation {
            inner: Arc::clone(&self.inner),
            id,
        })
    }

    pub fn held_funding(&self) -> Result<HeldFunding, TrackerError> {
        Ok(self.inner.lock()?.held)
    }

    pub fn fee_budget(&self) -> Result<FeeBudget, TrackerError> {
        Ok(self.inner.lock()?.fee_budget)
    }

    pub fn subscribe_window_stop(&self) -> watch::Receiver<Option<WindowStopReason>> {
        self.inner.window_stop.subscribe()
    }

    pub fn mean_frame_to_post_ms(&self) -> Result<Option<f64>, TrackerError> {
        let state = self.inner.lock()?;
        if self.inner.max_mean_frame_to_post.is_none() || state.counters.attempts == 0 {
            return Ok(None);
        }
        Ok(Some(
            state.post_latency_nanos as f64 / state.counters.attempts as f64 / 1e6,
        ))
    }

    pub fn halt_on_channel_overflow(&self, channel: &'static str) -> Result<(), TrackerError> {
        if self.inner.max_mean_frame_to_post.is_some() {
            let _state = self.inner.lock()?;
            self.inner
                .stop_window(WindowStopReason::ChannelOverflow(channel));
        }
        Ok(())
    }

    pub fn pending_count(&self) -> Result<usize, TrackerError> {
        Ok(self.inner.lock()?.by_signature.len())
    }

    pub fn pollable_count(&self) -> Result<usize, TrackerError> {
        self.pending_count()
    }

    pub fn note_elapsed(&self) -> Result<(), TrackerError> {
        for attempt in self.elapsed_at(Instant::now())? {
            println!(
                "{}",
                json!({
                    "stage":"trade_status", "signature":attempt.signature.to_string(),
                    "acknowledged":attempt.acknowledged,
                    "observation":{
                        "outcome":"unknown_after_status_window",
                        "status_window_ms":STATUS_WINDOW.as_millis(),
                        "last_valid_block_height":attempt.last_valid_block_height,
                        "observed_inclusion_slot":attempt.observed_inclusion_slot,
                        "observed_finalized_slot":attempt.inclusion.map(|inclusion| inclusion.slot),
                        "still_polling":true,
                        "fee_reservation":"held"
                    }
                })
            );
        }
        Ok(())
    }

    pub fn note_unresolved_at_shutdown(&self) -> Result<(), TrackerError> {
        let unresolved = {
            let mut state = self.inner.lock()?;
            state
                .attempts
                .values_mut()
                .filter_map(|attempt| attempt.pending.as_mut())
                .filter(|attempt| !attempt.shutdown_reported)
                .map(|attempt| {
                    attempt.shutdown_reported = true;
                    attempt.clone()
                })
                .collect::<Vec<_>>()
        };
        for attempt in unresolved {
            println!(
                "{}",
                json!({
                    "stage":"trade_status", "signature":attempt.signature.to_string(),
                    "acknowledged":attempt.acknowledged,
                    "observation":{
                        "outcome":"unknown_at_shutdown",
                        "last_valid_block_height":attempt.last_valid_block_height,
                        "observed_inclusion_slot":attempt.observed_inclusion_slot,
                        "observed_finalized_slot":attempt.inclusion.map(|inclusion| inclusion.slot),
                        "fee_reservation":"held"
                    }
                })
            );
        }
        Ok(())
    }

    fn elapsed_at(&self, now: Instant) -> Result<Vec<PendingAttempt>, TrackerError> {
        let mut state = self.inner.lock()?;
        let mut elapsed = Vec::new();
        for attempt in state
            .attempts
            .values_mut()
            .filter_map(|attempt| attempt.pending.as_mut())
        {
            if attempt.diagnostic_at <= now && !attempt.diagnostic_reported {
                attempt.diagnostic_reported = true;
                elapsed.push(attempt.clone());
            }
        }
        state.counters.unknown_after_window += elapsed.len() as u64;
        Ok(elapsed)
    }

    pub fn counters(&self) -> Result<TradeCounters, TrackerError> {
        let state = self.inner.lock()?;
        Ok(TradeCounters {
            unresolved: state.by_signature.len(),
            ..state.counters
        })
    }

    pub fn in_flight(&self) -> Result<usize, TrackerError> {
        Ok(self.inner.lock()?.attempts.len())
    }

    pub fn mark_ack(&self, signature: Signature) -> Result<bool, TrackerError> {
        let mut state = self.inner.lock()?;
        let Some(id) = state.by_signature.get(&signature).copied() else {
            return Ok(false);
        };
        let Some(pending) = state
            .attempts
            .get_mut(&id)
            .and_then(|attempt| attempt.pending.as_mut())
        else {
            return Ok(false);
        };
        pending.acknowledged = true;
        Ok(true)
    }

    /// Intended for one outside-the-hot-path Tokio task. RPC failures do not
    /// change reservations or produce terminal events.
    pub async fn run(&self, rpc: &Rpc) {
        loop {
            match self.poll_once(rpc).await {
                Ok(report) => {
                    for event in report.outcomes {
                        let observation = match event.outcome {
                            TerminalOutcome::Finalized {
                                slot,
                                transaction_error,
                                fee_lamports,
                                failure_class,
                            } => json!({
                                "outcome":if transaction_error.is_null() { "finalized_success" } else { "finalized_revert" },
                                "slot":slot, "err":transaction_error, "fee_lamports":fee_lamports,
                                "failure_class":failure_class
                            }),
                            TerminalOutcome::VerifiedExpired { proof } => json!({
                                "outcome":"verified_expired",
                                "block_height":proof.fence.block_height,
                                "finalized_slot":proof.fence.absolute_slot,
                                "status_context_slot":proof.status_context_slot,
                                "last_valid_block_height":proof.last_valid_block_height,
                                "fee_lamports":0
                            }),
                        };
                        println!(
                            "{}",
                            json!({"stage":"trade_status", "signature":event.signature.to_string(), "acknowledged":event.acknowledged, "observation":observation})
                        );
                    }
                    for error in report.proof_errors {
                        eprintln!("trade settlement proof pending: {error}");
                    }
                }
                Err(error) => eprintln!("trade status read unavailable: {error}"),
            }
            if let Err(error) = self.note_elapsed() {
                eprintln!("trade status window unavailable: {error}");
            }
            tokio::time::sleep(STATUS_POLL_PERIOD).await;
        }
    }

    pub async fn poll_once(&self, rpc: &Rpc) -> Result<TrackerPoll, TrackerError> {
        let pending: Vec<_> = self
            .inner
            .lock()?
            .attempts
            .values()
            .filter_map(|entry| entry.pending.as_ref())
            .cloned()
            .collect();
        if pending.is_empty() {
            return Ok(TrackerPoll::default());
        }
        let mut report = TrackerPoll::default();
        let fence = match self.expiry_fence(rpc, &pending).await {
            Ok(fence) => fence,
            Err(error) => {
                report.proof_errors.push(error);
                None
            }
        };
        let signatures: Vec<_> = pending
            .iter()
            .map(|row| row.signature.to_string())
            .collect();
        let config = match fence {
            Some(fence) => json!({
                "searchTransactionHistory":true,
                "commitment":"finalized",
                "minContextSlot":fence.absolute_slot
            }),
            None => json!({"searchTransactionHistory":true}),
        };
        let Some(responses) = tracker_read::<ContextResponse<Vec<Option<SignatureStatus>>>>(
            rpc,
            Instant::now() + TRACKER_RPC_TIMEOUT,
            "getSignatureStatuses",
            json!([signatures, config]),
        )
        .await?
        else {
            return Ok(report);
        };
        if responses.value.len() != pending.len() {
            return Err(NetworkError::Response("getSignatureStatuses").into());
        }

        let fence = fence.filter(|fence| {
            if !responses.context.covers_finalized_fence(*fence) {
                report
                    .proof_errors
                    .push(NetworkError::Response("getSignatureStatuses finalized fence").into());
                false
            } else {
                true
            }
        });
        self.check_structural_status_batch(&pending, &responses)?;
        for (entry, status) in pending.into_iter().zip(responses.value) {
            if status.as_ref().is_some_and(|row| {
                row.slot < entry.status_floor_slot || row.slot > responses.context.slot
            }) {
                report
                    .proof_errors
                    .push(NetworkError::Response("getSignatureStatuses").into());
                continue;
            }
            let status_absent = status.is_none();
            let inclusion = match (entry.inclusion.as_ref(), status) {
                (known, Some(row)) if row.confirmation_status.as_deref() == Some("finalized") => {
                    if known.is_some_and(|inclusion| {
                        inclusion.slot != row.slot
                            || inclusion
                                .status_error
                                .as_ref()
                                .is_some_and(|error| error != &row.err)
                    }) {
                        report
                            .proof_errors
                            .push(NetworkError::Response("getSignatureStatuses").into());
                        continue;
                    }
                    let inclusion = FinalizedInclusion {
                        slot: row.slot,
                        status_error: Some(row.err),
                    };
                    self.record_inclusion(entry.signature, row.slot, Some(inclusion.clone()))?;
                    Some(inclusion)
                }
                (known, Some(row)) if row.confirmation_status.as_deref() == Some("confirmed") => {
                    self.record_inclusion(entry.signature, row.slot, None)?;
                    if known.is_none()
                        && let Err(error) = self
                            .check_confirmed_failure(rpc, entry.signature, row)
                            .await
                    {
                        report.proof_errors.push(error);
                    }
                    known.cloned()
                }
                (known, _) => known.cloned(),
            };
            let outcome = if let Some(inclusion) = inclusion {
                finalized_outcome(rpc, entry.signature, &inclusion).await
            } else if let Some(fence) = fence
                && status_absent
                && fence.covers(&entry)
            {
                self.expiry_outcome(rpc, &entry, fence, responses.context.slot)
                    .await
            } else {
                continue;
            };
            match outcome {
                Ok(Some(outcome)) => report
                    .outcomes
                    .extend(self.settle(entry.signature, outcome)?),
                Ok(None) => {}
                Err(error) => report.proof_errors.push(error),
            }
        }
        Ok(report)
    }

    async fn expiry_fence(
        &self,
        rpc: &Rpc,
        pending: &[PendingAttempt],
    ) -> Result<Option<FinalizedFence>, TrackerError> {
        let now = Instant::now();
        let capability = self.inner.lock()?.finalized_history_supported;
        if capability == Some(false)
            || !pending
                .iter()
                .any(|entry| entry.diagnostic_at <= now && entry.observed_inclusion_slot.is_none())
        {
            return Ok(None);
        }
        let Some(fence) = tracker_read::<FinalizedFence>(
            rpc,
            Instant::now() + TRACKER_RPC_TIMEOUT,
            "getEpochInfo",
            json!([{"commitment":"finalized"}]),
        )
        .await?
        else {
            return Ok(None);
        };
        if fence.block_height == 0 || fence.block_height > fence.absolute_slot {
            return Err(NetworkError::Response("getEpochInfo finalized fence").into());
        }
        if !pending
            .iter()
            .any(|entry| entry.diagnostic_at <= now && fence.covers(entry))
        {
            return Ok(None);
        }
        let supported = if let Some(supported) = capability {
            supported
        } else {
            let Some(version) = tracker_read::<RpcVersion>(
                rpc,
                Instant::now() + TRACKER_RPC_TIMEOUT,
                "getVersion",
                json!([]),
            )
            .await?
            else {
                return Ok(None);
            };
            let supported = supports_finalized_history(&version.solana_core);
            self.inner.lock()?.finalized_history_supported = Some(supported);
            println!(
                "{}",
                json!({"stage":"TRACKER_HISTORY_CAPABILITY","finalized_min_context":supported})
            );
            supported
        };
        Ok(supported.then_some(fence))
    }

    async fn expiry_outcome(
        &self,
        rpc: &Rpc,
        entry: &PendingAttempt,
        fence: FinalizedFence,
        status_context_slot: u64,
    ) -> Result<Option<TerminalOutcome>, TrackerError> {
        let Some(transaction) =
            read_finalized_transaction(rpc, entry.signature, fence.absolute_slot).await?
        else {
            return Ok(None);
        };
        let Some(transaction) = transaction else {
            return Ok(Some(TerminalOutcome::VerifiedExpired {
                proof: ExpiryProof {
                    fence,
                    status_context_slot,
                    last_valid_block_height: entry.last_valid_block_height,
                },
            }));
        };
        let signature = entry.signature.to_string();
        if transaction.slot < entry.status_floor_slot
            || transaction.slot > status_context_slot
            || transaction.transaction.signatures.first() != Some(&signature)
        {
            return Err(NetworkError::Response("getTransaction finalized history").into());
        }
        let inclusion = FinalizedInclusion {
            slot: transaction.slot,
            status_error: None,
        };
        self.record_inclusion(entry.signature, transaction.slot, Some(inclusion.clone()))?;
        validate_inclusion_metadata(Some(transaction), &signature, &inclusion).map(Some)
    }

    fn record_inclusion(
        &self,
        signature: Signature,
        slot: u64,
        inclusion: Option<FinalizedInclusion>,
    ) -> Result<(), TrackerError> {
        let mut state = self.inner.lock()?;
        if let Some(id) = state.by_signature.get(&signature).copied()
            && let Some(entry) = state
                .attempts
                .get_mut(&id)
                .and_then(|attempt| attempt.pending.as_mut())
        {
            entry.observed_inclusion_slot.get_or_insert(slot);
            if let Some(inclusion) = inclusion
                && entry
                    .inclusion
                    .as_ref()
                    .is_none_or(|old| old.status_error.is_none())
            {
                if self.inner.max_mean_frame_to_post.is_some()
                    && let Some(error) = &inclusion.status_error
                    && let Some(class) = finalized_failure_class(error, None)
                {
                    self.inner
                        .stop_window(WindowStopReason::StructuralFailure(class));
                }
                entry.inclusion = Some(inclusion);
            }
        }
        Ok(())
    }

    fn claim_confirmed_error_check(
        &self,
        signature: Signature,
        slot: u64,
        error: &Value,
    ) -> Result<bool, TrackerError> {
        // A custom error or generic program failure needs the program logs
        // to distinguish a structural fault from an ordinary DEX revert.
        let detail = instruction_failure(error);
        if self.inner.max_mean_frame_to_post.is_none()
            || (detail.get("Custom").and_then(Value::as_u64).is_none()
                && detail.as_str() != Some("ProgramFailedToComplete"))
        {
            return Ok(false);
        }
        let mut state = self.inner.lock()?;
        if self.inner.window_stop.borrow().is_some() {
            return Ok(false);
        }
        let Some(id) = state.by_signature.get(&signature).copied() else {
            return Ok(false);
        };
        let Some(entry) = state
            .attempts
            .get_mut(&id)
            .and_then(|attempt| attempt.pending.as_mut())
        else {
            return Ok(false);
        };
        if entry
            .checked_confirmed_error_slot
            .is_some_and(|checked_slot| slot <= checked_slot)
        {
            return Ok(false);
        }
        entry.checked_confirmed_error_slot = Some(slot);
        Ok(true)
    }

    fn check_structural_status_batch(
        &self,
        pending: &[PendingAttempt],
        responses: &ContextResponse<Vec<Option<SignatureStatus>>>,
    ) -> Result<(), TrackerError> {
        if self.inner.max_mean_frame_to_post.is_none() {
            return Ok(());
        }
        // Check the whole batch before a transaction metadata read can delay
        // the stop for another signature.
        for (entry, status) in pending.iter().zip(&responses.value) {
            if let Some(row) = status
                && row.slot >= entry.status_floor_slot
                && row.slot <= responses.context.slot
                && matches!(
                    row.confirmation_status.as_deref(),
                    Some("confirmed" | "finalized")
                )
                && entry.inclusion.as_ref().is_none_or(|known| {
                    known.slot == row.slot
                        && known
                            .status_error
                            .as_ref()
                            .is_none_or(|error| error == &row.err)
                })
                && let Some(class) = finalized_failure_class(&row.err, None)
            {
                self.halt_for_structural_failure(class)?;
                break;
            }
        }
        Ok(())
    }

    async fn check_confirmed_failure(
        &self,
        rpc: &Rpc,
        signature: Signature,
        row: SignatureStatus,
    ) -> Result<(), TrackerError> {
        if !self.claim_confirmed_error_check(signature, row.slot, &row.err)? {
            return Ok(());
        }
        let Some(Some(transaction)) =
            read_transaction_at_commitment(rpc, signature, row.slot, "confirmed").await?
        else {
            return Ok(());
        };
        let evidence = FinalizedInclusion {
            slot: row.slot,
            status_error: Some(row.err),
        };
        if let TerminalOutcome::Finalized {
            failure_class: Some(class),
            ..
        } = validate_inclusion_metadata(Some(transaction), &signature.to_string(), &evidence)?
        {
            self.halt_for_structural_failure(class)?;
        }
        Ok(())
    }

    fn halt_for_structural_failure(
        &self,
        class: FinalizedFailureClass,
    ) -> Result<(), TrackerError> {
        let _state = self.inner.lock()?;
        self.inner
            .stop_window(WindowStopReason::StructuralFailure(class));
        Ok(())
    }

    fn settle(
        &self,
        signature: Signature,
        outcome: TerminalOutcome,
    ) -> Result<Option<TrackOutcome>, TrackerError> {
        let mut state = self.inner.lock()?;
        let Some(&id) = state.by_signature.get(&signature) else {
            return Ok(None);
        };
        let Some(pending) = state
            .attempts
            .get(&id)
            .and_then(|attempt| attempt.pending.as_ref())
        else {
            return Ok(None);
        };
        if let TerminalOutcome::VerifiedExpired { proof } = &outcome
            && (!proof.fence.covers(pending)
                || proof.status_context_slot < proof.fence.absolute_slot
                || proof.last_valid_block_height != pending.last_valid_block_height)
        {
            return Ok(None);
        }
        state.by_signature.remove(&signature);
        let Some(entry) = remove_entry(&mut state, id) else {
            return Ok(None);
        };
        match &outcome {
            TerminalOutcome::Finalized {
                slot,
                transaction_error,
                fee_lamports,
                failure_class,
            } => {
                let reverted = !transaction_error.is_null();
                state.paid_slot = Some(
                    state
                        .paid_slot
                        .map_or(*slot, |observed| observed.max(*slot)),
                );
                state.counters.landed += 1;
                state.counters.reverted += u64::from(reverted);
                if !reverted {
                    // A successful route can leave transit dust. A newer bank slot
                    // alone does not prove that the ATA update has been observed.
                    state
                        .transit_mints_needing_recheck
                        .extend(entry.transit_mints.into_iter().flatten());
                }
                let budget = &mut state.fee_budget;
                if self.inner.max_mean_frame_to_post.is_some() {
                    if let Some(class) = failure_class {
                        self.inner
                            .stop_window(WindowStopReason::StructuralFailure(*class));
                    }
                    budget.record_fee(*fee_lamports, entry.network_fee_lamports, reverted);
                    budget.halt_if_exhausted(budget.finalized_fee_lamports);
                    if let Some(reason) = budget.halt_reason {
                        self.inner
                            .stop_window(WindowStopReason::NetworkFeeBudget(reason));
                    }
                } else {
                    budget.record_finalized(*fee_lamports, entry.network_fee_lamports, reverted);
                }
            }
            TerminalOutcome::VerifiedExpired { .. } => state.counters.expired += 1,
        }
        let acknowledged = entry.pending.is_some_and(|pending| pending.acknowledged);
        Ok(Some(TrackOutcome {
            signature,
            acknowledged,
            outcome,
        }))
    }
}

impl Reservation {
    /// A signed dry-run exercises route admission and the same cooldown. Its
    /// reservation is released immediately because no transport was attempted.
    pub fn finish_dry_run(self) -> Result<(), TrackerError> {
        let mut state = self.inner.lock()?;
        let entry = remove_entry(&mut state, self.id).ok_or(TrackerError::InvalidAttempt)?;
        state.cooldowns.insert(entry.route, Instant::now());
        Ok(())
    }

    pub fn commit(
        self,
        signature: Signature,
        blockhash: BlockhashState,
        scan_floor_slot: u64,
    ) -> Result<(), TrackerError> {
        self.commit_at(signature, blockhash, scan_floor_slot, Instant::now())
    }

    fn commit_at(
        self,
        signature: Signature,
        blockhash: BlockhashState,
        scan_floor_slot: u64,
        now: Instant,
    ) -> Result<(), TrackerError> {
        self.commit_if(signature, blockhash, scan_floor_slot, || {
            Ok::<_, std::convert::Infallible>(now)
        })?
        .map(|_| ())
        .map_err(|never| match never {})
    }

    /// The transport gate runs after waiting for the tracker lock. Its refusal
    /// leaves the reservation uncommitted; Drop releases all held balances.
    pub(crate) fn commit_if<E>(
        self,
        signature: Signature,
        blockhash: BlockhashState,
        scan_floor_slot: u64,
        admit: impl FnOnce() -> Result<Instant, E>,
    ) -> Result<Result<Instant, E>, TrackerError> {
        self.commit_inner(signature, blockhash, scan_floor_slot, None, admit)
    }

    /// Samples the first transport admission for a unique signature. Dual
    /// delivery shares the same commit, so its second branch adds no sample.
    pub(crate) fn commit_with_post_timing_if<E>(
        self,
        signature: Signature,
        blockhash: BlockhashState,
        scan_floor_slot: u64,
        frame_received_at: Instant,
        admit: impl FnOnce() -> Result<Instant, E>,
    ) -> Result<Result<Instant, E>, TrackerError> {
        self.commit_inner(
            signature,
            blockhash,
            scan_floor_slot,
            Some(frame_received_at),
            admit,
        )
    }

    fn commit_inner<E>(
        self,
        signature: Signature,
        blockhash: BlockhashState,
        scan_floor_slot: u64,
        frame_received_at: Option<Instant>,
        admit: impl FnOnce() -> Result<Instant, E>,
    ) -> Result<Result<Instant, E>, TrackerError> {
        if signature == Signature::default()
            || blockhash.blockhash == [0; 32]
            || blockhash.last_valid_block_height == 0
            || scan_floor_slot == 0
            || blockhash.context_slot == 0
        {
            return Err(TrackerError::InvalidAttempt);
        }
        let mut state = self.inner.lock()?;
        if let Some(reason) = *self.inner.window_stop.borrow() {
            return Err(TrackerError::WindowHalted(reason));
        }
        if self.inner.max_mean_frame_to_post.is_some() && frame_received_at.is_none() {
            return Err(TrackerError::InvalidAttempt);
        }
        if let Some(reason) = state.fee_budget.halt_reason {
            return Err(TrackerError::RevertFeeBudgetHalted(reason));
        }
        if state.used_signatures.contains(&signature) {
            return Err(TrackerError::DuplicateSignature);
        }
        let entry = state
            .attempts
            .get_mut(&self.id)
            .ok_or(TrackerError::InvalidAttempt)?;
        if entry.funding.wsol_lamports > self.inner.max_trade_input_lamports {
            return Err(TrackerError::TradeInputLimit);
        }
        let now = match admit() {
            Ok(now) => now,
            Err(error) => return Ok(Err(error)),
        };
        entry.pending = Some(PendingAttempt {
            signature,
            status_floor_slot: scan_floor_slot
                .min(blockhash.context_slot)
                .saturating_sub(1),
            submitted_slot: scan_floor_slot.max(blockhash.context_slot),
            last_valid_block_height: blockhash.last_valid_block_height,
            diagnostic_at: now + STATUS_WINDOW,
            acknowledged: false,
            observed_inclusion_slot: None,
            checked_confirmed_error_slot: None,
            inclusion: None,
            diagnostic_reported: false,
            shutdown_reported: false,
        });
        let route = entry.route;
        state.cooldowns.insert(route, now);
        state.by_signature.insert(signature, self.id);
        state.used_signatures.insert(signature);
        state.counters.attempts += 1;
        if let Some(limit) = self.inner.max_mean_frame_to_post
            && let Some(frame) = frame_received_at
        {
            state.post_latency_nanos = state
                .post_latency_nanos
                .saturating_add(now.saturating_duration_since(frame).as_nanos());
            if state.post_latency_nanos
                > limit
                    .as_nanos()
                    .saturating_mul(state.counters.attempts.into())
            {
                self.inner
                    .stop_window(WindowStopReason::MeanFrameToPostExceeded);
            }
        }
        Ok(Ok(now))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.lock()
            && state
                .attempts
                .get(&self.id)
                .is_some_and(|entry| entry.pending.is_none())
        {
            remove_entry(&mut state, self.id);
        }
    }
}

fn remove_entry(state: &mut TrackerState, id: u64) -> Option<Attempt> {
    let entry = state.attempts.remove(&id)?;
    state.held.wsol_lamports -= entry.funding.wsol_lamports;
    state.held.native_lamports -= entry.funding.native_lamports;
    state.fee_budget.reserved_fee_lamports -= entry.network_fee_lamports;
    Some(entry)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    slot: u64,
    api_version: Option<String>,
}

impl Context {
    fn covers_finalized_fence(&self, fence: FinalizedFence) -> bool {
        self.slot >= fence.absolute_slot
            && self
                .api_version
                .as_deref()
                .is_none_or(supports_finalized_history)
    }
}

#[derive(Deserialize)]
struct ContextResponse<T> {
    context: Context,
    value: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignatureStatus {
    slot: u64,
    confirmation_status: Option<String>,
    err: Value,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FinalizedFence {
    absolute_slot: u64,
    block_height: u64,
}

impl FinalizedFence {
    fn covers(self, attempt: &PendingAttempt) -> bool {
        self.absolute_slot >= attempt.submitted_slot
            && self.block_height > attempt.last_valid_block_height
            && attempt.observed_inclusion_slot.is_none()
    }
}

#[derive(Deserialize)]
struct RpcVersion {
    #[serde(rename = "solana-core")]
    solana_core: String,
}

fn supports_finalized_history(version: &str) -> bool {
    // Older Agave ignores commitment/minContextSlot on getSignatureStatuses.
    let mut parts = version.split(['-', '+']).next().unwrap_or("").split('.');
    let major = parts.next().and_then(|part| part.parse::<u64>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
    let patch = parts.next().and_then(|part| part.parse::<u64>().ok());
    matches!(
        (major, minor, patch),
        (Some(4), Some(4..), Some(_)) | (Some(5..), Some(_), Some(_))
    )
}

#[derive(Deserialize)]
struct FinalizedTransaction {
    slot: u64,
    transaction: TransactionSignatures,
    meta: Option<TransactionFee>,
}

#[derive(Deserialize)]
struct TransactionSignatures {
    signatures: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransactionFee {
    fee: u64,
    err: Value,
    log_messages: Option<Vec<String>>,
}

async fn finalized_outcome(
    rpc: &Rpc,
    signature: Signature,
    inclusion: &FinalizedInclusion,
) -> Result<Option<TerminalOutcome>, TrackerError> {
    let Some(response) = read_finalized_transaction(rpc, signature, inclusion.slot).await? else {
        return Ok(None);
    };
    validate_inclusion_metadata(response, &signature.to_string(), inclusion).map(Some)
}

async fn read_finalized_transaction(
    rpc: &Rpc,
    signature: Signature,
    min_context_slot: u64,
) -> Result<Option<Option<FinalizedTransaction>>, TrackerError> {
    read_transaction_at_commitment(rpc, signature, min_context_slot, "finalized").await
}

async fn read_transaction_at_commitment(
    rpc: &Rpc,
    signature: Signature,
    min_context_slot: u64,
    commitment: &'static str,
) -> Result<Option<Option<FinalizedTransaction>>, TrackerError> {
    tracker_read(
        rpc,
        Instant::now() + TRACKER_RPC_TIMEOUT,
        "getTransaction",
        json!([signature.to_string(), {
            "commitment":commitment,
            "minContextSlot":min_context_slot,
            "encoding":"json",
            "maxSupportedTransactionVersion":0
        }]),
    )
    .await
}

async fn tracker_read<T: DeserializeOwned>(
    rpc: &Rpc,
    deadline: Instant,
    method: &'static str,
    params: Value,
) -> Result<Option<T>, TrackerError> {
    if Instant::now() >= deadline {
        return Ok(None);
    }
    let deadline = tokio::time::Instant::from_std(deadline);
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Ok(None),
        response = rpc.tracker_call(method, params, deadline) => response.map_err(Into::into),
    }
}

fn validate_inclusion_metadata(
    response: Option<FinalizedTransaction>,
    signature: &str,
    inclusion: &FinalizedInclusion,
) -> Result<TerminalOutcome, TrackerError> {
    let invalid = || NetworkError::Response("getTransaction inclusion metadata");
    let response = response.ok_or_else(invalid)?;
    let meta = response.meta.ok_or_else(invalid)?;
    if response.slot != inclusion.slot
        || response.transaction.signatures.first().map(String::as_str) != Some(signature)
        || inclusion
            .status_error
            .as_ref()
            .is_some_and(|expected| *expected != meta.err)
    {
        return Err(invalid().into());
    }
    Ok(TerminalOutcome::Finalized {
        slot: inclusion.slot,
        failure_class: finalized_failure_class(&meta.err, meta.log_messages.as_deref()),
        transaction_error: meta.err,
        fee_lamports: meta.fee,
    })
}

fn finalized_failure_class(
    error: &Value,
    logs: Option<&[String]>,
) -> Option<FinalizedFailureClass> {
    let instruction_error = instruction_failure(error);
    if let Some(code) = instruction_error.as_str() {
        return match code {
            "AccountNotFound" | "MissingAccount" | "NotEnoughAccountKeys" => {
                Some(FinalizedFailureClass::MissingAccount)
            }
            "ComputationalBudgetExceeded" => Some(FinalizedFailureClass::ComputeLimitExceeded),
            "InvalidAccountData"
            | "InvalidInstructionData"
            | "IncorrectProgramId"
            | "InvalidProgramForExecution"
            | "UnsupportedProgramId" => Some(FinalizedFailureClass::InstructionAbi),
            "ProgramFailedToComplete"
                if logs.unwrap_or_default().iter().any(|line| {
                    line.starts_with("Program ")
                        && line
                            .split_once(" failed: ")
                            .is_some_and(|(_, detail)| detail.starts_with("exceeded CUs meter"))
                }) =>
            {
                Some(FinalizedFailureClass::ComputeLimitExceeded)
            }
            _ => None,
        };
    }

    // Custom numbers are program-specific. Require the exact Anchor error
    // code and number from the failed transaction; the CPI gain guard's
    // Custom(1), for example, is an ordinary trading revert.
    let custom = instruction_error.get("Custom")?.as_u64()?;
    let code = logs?.iter().rev().find_map(|line| {
        if !line.starts_with("Program log: AnchorError ") {
            return None;
        }
        let (_, description) = line.split_once(". Error Code: ")?;
        let (code, number) = description.split_once(". Error Number: ")?;
        let (number, _) = number.split_once('.')?;
        Some((code, number.parse::<u64>().ok()?))
    })?;
    if code.1 != custom {
        return None;
    }
    match code.0 {
        "AccountNotEnoughKeys"
        | "AccountNotInitialized"
        | "NotEnoughTickArrayAccount"
        | "NotEnoughTickArrayAccounts" => Some(FinalizedFailureClass::MissingAccount),
        "InstructionMissing"
        | "InstructionFallbackNotFound"
        | "InstructionDidNotDeserialize"
        | "InstructionDidNotSerialize"
        | "AccountDiscriminatorNotFound"
        | "AccountDiscriminatorMismatch"
        | "AccountDidNotDeserialize"
        | "AccountDidNotSerialize"
        | "AccountNotMutable"
        | "AccountOwnedByWrongProgram"
        | "InvalidProgramId"
        | "InvalidProgramExecutable"
        | "AccountNotSigner" => Some(FinalizedFailureClass::InstructionAbi),
        _ => None,
    }
}

fn instruction_failure(error: &Value) -> &Value {
    error
        .get("InstructionError")
        .and_then(|item| item.get(1))
        .unwrap_or(error)
}


