//! Background discovery and single-read bank assembly.
//!
//! Candidate discovery uses DEX market data and exact PumpSwap mint filters.
//! Each admitted pool or route is read in its entirety in one finalized RPC
//! response. Dependencies from different responses are never merged to create
//! a quote bank.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use solana_pubkey::pubkey;
use thiserror::Error;
use tokio::time::{Instant, sleep_until};

use crate::{
    config::DEFAULT_PUMP_PROGRAM_ACCOUNTS_RPS,
    dex::{self, DexKind, QuoteError, registered_mints, token_vault_amount},
    router::{
        graph::{GraphError, PoolEntry, Route, RouteGraph, USDC, USDT, WSOL},
        spot::pool_spot,
    },
    state::{Bank, PoolState, Pubkey, StateStore},
};

use super::{
    NetworkError,
    discovery::{contains_excluded_mint, ordered_pair, token_in_base_market},
    discovery_pairs::shortlist_pool_addresses,
    rpc::{ACCOUNT_BATCH_LIMIT, Rpc},
};

pub const CLOCK: Pubkey = pubkey!("SysvarC1ock11111111111111111111111111111111");
const PUMP_FEE_CONFIG: Pubkey = pubkey!("5PHirr8joyTMp9JMm6nW7hNDVyEYdkzDqazxPD7RaTjx");
const PUMP_GLOBAL_CONFIG: Pubkey = pubkey!("ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw");
const OPENBOOK: Pubkey = pubkey!("srmqPvymJeFKQ4zGQed1GFppgkRHL9kaELCbyksJtPX");
const SERUM_V3: Pubkey = pubkey!("9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin");
const PLAN_READ_LIMIT: usize = 3;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error(transparent)]
    Network(#[from] NetworkError),
    #[error(transparent)]
    Quote(#[from] QuoteError),
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error("route closure exceeds {ACCOUNT_BATCH_LIMIT} accounts in one RPC read")]
    TooWide,
    #[error("pool dependencies moved during discovery")]
    DependenciesChanged,
    #[error("finalized bank {bank} has Clock slot {clock}")]
    ClockMismatch { bank: u64, clock: u64 },
    #[error("discovery produced no route with the configured SOL depth")]
    NoRoutes,
    #[error("indexed graph has {found} active pools and exceeds configured cap {limit}")]
    TooManyActivePools { found: usize, limit: usize },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolPlan {
    pub address: Pubkey,
    pub dex: DexKind,
    pub mints: [Pubkey; 2],
    pub vaults: [Pubkey; 2],
    /// Full output for the filtered account subscription, including planned
    /// adjacent addresses even when their accounts are currently uninitialized.
    pub watch: Vec<Pubkey>,
    /// Keys that must resolve at admission. A directional quote may also
    /// require an adjacent array if the swap reaches it.
    pub required: Vec<Pubkey>,
    /// Moving TickArray/BinArray addresses, excluding bitmap and static accounts.
    pub(crate) rolling_pages: Vec<Pubkey>,
}

impl PoolPlan {
    pub fn has_rolling_arrays(&self) -> bool {
        matches!(
            self.dex,
            DexKind::OrcaWhirlpool | DexKind::RaydiumClmm | DexKind::MeteoraDlmm
        )
    }

    /// StateStore registration binds the dependencies that must exist. The
    /// routing graph still indexes the whole watch set, including proven nulls.
    pub fn required_state(&self) -> PoolState {
        PoolState {
            address: self.address,
            dex: self.dex,
            mints: self.mints,
            dependencies: Arc::from(self.required.clone()),
        }
    }
}

/// Conservative maximum of both directional DEX fee rates from this bank.
/// The rounded-up basis points allow an exact integer upper-cap comparison.
/// A report is specific to the bank's slot and is not a permanent fee cap.
pub fn pool_fee_bps(bank: &Bank, plan: &PoolPlan) -> Result<u16, QuoteError> {
    let clock = bank.clock().ok_or(QuoteError::MissingAccount(CLOCK))?;
    if clock.slot != bank.slot() || registered_mints(bank, plan.dex, plan.address)? != plan.mints {
        return Err(QuoteError::InvalidAccount(plan.address));
    }
    let [first, second] = plan.mints;
    let first = dex::directional_fee_bps(bank, plan.dex, plan.address, first)?;
    let second = dex::directional_fee_bps(bank, plan.dex, plan.address, second)?;
    Ok(first.max(second))
}

pub struct IndexedPool {
    pub entry: PoolEntry,
    pub bank: Arc<Bank>,
    pub plan: PoolPlan,
}

#[derive(Debug)]
pub struct RejectedPool {
    pub address: Pubkey,
    pub reason: String,
}

pub struct IndexSnapshot {
    pub graph: RouteGraph,
    pub pools: HashMap<Pubkey, IndexedPool>,
    pub watch: Vec<Pubkey>,
    pub rejected: Vec<RejectedPool>,
    pub unsupported_program_pools: Vec<(Pubkey, Pubkey)>,
}

pub struct RouteAccounts {
    pub watch: Vec<Pubkey>,
    pub required: Vec<Pubkey>,
}

impl IndexSnapshot {
    fn plans_for_route(&self, route: &Route) -> Result<Vec<PoolPlan>, QuoteError> {
        route
            .legs()
            .iter()
            .map(|leg| {
                self.pools
                    .get(&leg.pool)
                    .map(|pool| pool.plan.clone())
                    .ok_or(QuoteError::MissingAccount(leg.pool))
            })
            .collect()
    }

    /// Ordered, deduplicated keys from the admitted route's pool plans.
    /// Clock is a route-wide dependency, separate from the graph triggers.
    pub fn route_accounts(&self, route: &Route) -> Result<RouteAccounts, IndexError> {
        let plans = self.plans_for_route(route)?;
        let watch = with_clock(plans.iter().flat_map(|plan| plan.watch.iter().copied()));
        if watch.len() > ACCOUNT_BATCH_LIMIT {
            return Err(IndexError::TooWide);
        }
        Ok(RouteAccounts {
            watch,
            required: with_clock(plans.iter().flat_map(|plan| plan.required.iter().copied())),
        })
    }
}

struct PlanFields {
    required: BTreeSet<Pubkey>,
    watch: BTreeSet<Pubkey>,
    rolling_pages: Vec<Pubkey>,
}

impl PlanFields {
    fn new(pool: Pubkey, mints: [Pubkey; 2], vaults: [Pubkey; 2]) -> Self {
        let required = [pool, mints[0], mints[1], vaults[0], vaults[1]]
            .into_iter()
            .collect();
        Self {
            required,
            watch: BTreeSet::new(),
            rolling_pages: Vec::new(),
        }
    }

    fn require(&mut self, keys: impl IntoIterator<Item = Pubkey>) {
        self.required.extend(keys);
    }

    fn watch(&mut self, keys: impl IntoIterator<Item = Pubkey>) {
        self.watch.extend(keys);
    }

    fn finish(
        mut self,
        address: Pubkey,
        dex: DexKind,
        mints: [Pubkey; 2],
        vaults: [Pubkey; 2],
    ) -> PoolPlan {
        self.watch.extend(self.required.iter().copied());
        self.watch.insert(CLOCK);
        PoolPlan {
            address,
            dex,
            mints,
            vaults,
            required: self.required.into_iter().collect(),
            watch: self.watch.into_iter().collect(),
            rolling_pages: self.rolling_pages,
        }
    }
}

fn field<const N: usize>(
    data: &[u8],
    offset: usize,
    account: Pubkey,
) -> Result<[u8; N], QuoteError> {
    data.get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(QuoteError::InvalidAccount(account))
}

fn key(data: &[u8], offset: usize, account: Pubkey) -> Result<Pubkey, QuoteError> {
    Ok(Pubkey::new_from_array(field(data, offset, account)?))
}

fn pda(program: Pubkey, seeds: &[&[u8]], account: Pubkey) -> Result<Pubkey, QuoteError> {
    Pubkey::try_find_program_address(seeds, &program)
        .map(|pair| pair.0)
        .ok_or(QuoteError::InvalidAccount(account))
}

fn tick_window(
    data: &[u8],
    tick_at: usize,
    spacing_at: usize,
    ticks: i32,
    pool: Pubkey,
) -> Result<[i32; 3], QuoteError> {
    let tick = i32::from_le_bytes(field(data, tick_at, pool)?);
    let spacing = i32::from(u16::from_le_bytes(field(data, spacing_at, pool)?));
    if spacing == 0 || !(-443_636..=443_636).contains(&tick) {
        return Err(QuoteError::InvalidAccount(pool));
    }
    let width = spacing * ticks;
    let current = tick.div_euclid(width) * width;
    Ok([current - width, current, current + width])
}

fn market_closure(
    bank: &Bank,
    data: &[u8],
    pool: Pubkey,
    mints: [Pubkey; 2],
    fields: &mut PlanFields,
) -> Result<(), QuoteError> {
    let open_orders = key(data, 496, pool)?;
    let market = key(data, 528, pool)?;
    let program = key(data, 560, pool)?;
    if program != OPENBOOK && program != SERUM_V3 {
        return Err(QuoteError::InvalidAccount(pool));
    }
    fields.require([open_orders, market]);
    // The target orders and signer are instruction-address dependencies.
    // The signer PDA can be absent as an allocated System account.
    fields.watch([key(data, 592, pool)?]);

    // The initial header read can lack the Market bytes. Replanning after
    // that read exposes the rest of the closure before the final bank.
    if let Some(record) = bank.get(&market) {
        let bytes = &record.data;
        if record.owner != program
            || record.executable
            || bytes.len() < 388
            || &bytes[..5] != b"serum"
            || key(bytes, 13, market)? != market
            || [key(bytes, 53, market)?, key(bytes, 85, market)?] != mints
        {
            return Err(QuoteError::InvalidAccount(market));
        }
        fields.require([
            key(bytes, 117, market)?,
            key(bytes, 165, market)?,
            key(bytes, 253, market)?,
            key(bytes, 285, market)?,
            key(bytes, 317, market)?,
        ]);
        let nonce = field::<8>(bytes, 45, market)?;
        let authority = Pubkey::create_program_address(&[market.as_ref(), &nonce], &program)
            .map_err(|_| QuoteError::InvalidAccount(market))?;
        fields.watch([authority]);
    }
    Ok(())
}

fn vault_keys(data: &[u8], dex: DexKind, pool: Pubkey) -> Result<[Pubkey; 2], QuoteError> {
    let vault_offsets = match dex {
        DexKind::PumpSwap => [139, 171],
        DexKind::OrcaWhirlpool => [133, 213],
        DexKind::RaydiumClmm => [137, 169],
        DexKind::RaydiumCpmm => [72, 104],
        DexKind::RaydiumAmmV4 => [336, 368],
        DexKind::MeteoraDlmm => [152, 184],
    };
    let vaults = [
        key(data, vault_offsets[0], pool)?,
        key(data, vault_offsets[1], pool)?,
    ];
    if vaults[0] == vaults[1] {
        return Err(QuoteError::InvalidAccount(pool));
    }
    Ok(vaults)
}

pub(super) fn vaults_for_pool(
    bank: &Bank,
    dex: DexKind,
    pool: Pubkey,
) -> Result<[Pubkey; 2], QuoteError> {
    registered_mints(bank, dex, pool)?;
    let account = bank.get(&pool).ok_or(QuoteError::MissingAccount(pool))?;
    vault_keys(&account.data, dex, pool)
}

/// Reconstruct the watch plan immediately from the pool header in `bank`.
/// The caller may use an overlaid update for planning. Market execution must
/// separately use a validated coherent bank.
pub fn pool_plan(bank: &Bank, pool: Pubkey) -> Result<PoolPlan, QuoteError> {
    pool_plan_with_rolling(bank, pool, true)
}

/// The execution bank needs the base closure. The directional quote and
/// instruction builder each verify the pages and bitmaps they actually use.
pub(super) fn execution_pool_plan(bank: &Bank, pool: Pubkey) -> Result<PoolPlan, QuoteError> {
    pool_plan_with_rolling(bank, pool, false)
}

fn pool_plan_with_rolling(
    bank: &Bank,
    pool: Pubkey,
    include_rolling: bool,
) -> Result<PoolPlan, QuoteError> {
    let account = bank.get(&pool).ok_or(QuoteError::MissingAccount(pool))?;
    let program = account.owner;
    let dex = DexKind::from_program(program)?;
    let mints = registered_mints(bank, dex, pool)?;
    let data = &account.data;
    let vaults = vault_keys(data, dex, pool)?;
    let mut fields = PlanFields::new(pool, mints, vaults);
    match dex {
        DexKind::PumpSwap => fields.require([PUMP_GLOBAL_CONFIG, PUMP_FEE_CONFIG]),
        DexKind::OrcaWhirlpool => {
            fields.require([key(data, 8, pool)?]);
            if include_rolling {
                let starts = tick_window(data, 81, 41, 88, pool)?;
                let active = starts[1];
                let width = starts[2] - active;
                // SwapV2 can supply additional arrays beyond its three primary
                // accounts. Track the common nearby pages without requiring them
                // for pool admission or inserting them into an instruction.
                for offset in -4..=4 {
                    let start = active + offset * width;
                    let address = pda(
                        program,
                        &[b"tick_array", pool.as_ref(), start.to_string().as_bytes()],
                        pool,
                    )?;
                    fields.rolling_pages.push(address);
                    if offset == 0 {
                        fields.require([address]);
                    } else {
                        fields.watch([address]);
                    }
                }
            }
            let oracle = pda(program, &[b"oracle", pool.as_ref()], pool)?;
            if field::<2>(data, 41, pool)? != field::<2>(data, 43, pool)? {
                fields.require([oracle]);
            } else {
                fields.watch([oracle]);
            }
        }
        DexKind::RaydiumClmm => {
            fields.require([key(data, 9, pool)?, key(data, 201, pool)?]);
            if include_rolling {
                let starts = tick_window(data, 269, 235, 60, pool)?;
                let width = starts[1] - starts[0];
                // Sparse initialized pages can leave the inline bitmap even when
                // the geometric neighbors are inside it. Fetch the extension for
                // background planning without making it an admission requirement.
                if width < 15 * 60 {
                    fields.watch([pda(
                        program,
                        &[b"pool_tick_array_bitmap_extension", pool.as_ref()],
                        pool,
                    )?]);
                }
                for (page, start) in starts.into_iter().enumerate() {
                    let address = pda(
                        program,
                        &[b"tick_array", pool.as_ref(), &start.to_be_bytes()],
                        pool,
                    )?;
                    fields.rolling_pages.push(address);
                    let index = start.div_euclid(width);
                    if !(-512..512).contains(&index) {
                        let bitmap = pda(
                            program,
                            &[b"pool_tick_array_bitmap_extension", pool.as_ref()],
                            pool,
                        )?;
                        required_bitmap(
                            bank,
                            program,
                            pool,
                            bitmap,
                            1832,
                            [60, 150, 36, 219, 97, 128, 139, 153],
                            &mut fields,
                        )?;
                    }
                    if page == 1 {
                        fields.require([address]);
                    } else {
                        fields.watch([address]);
                    }
                }
                for address in dex::raydium_clmm::watch_instruction_tick_arrays(bank, pool)? {
                    if !fields.rolling_pages.contains(&address) {
                        fields.rolling_pages.push(address);
                        fields.watch([address]);
                    }
                }
            }
        }
        DexKind::RaydiumCpmm => fields.require([key(data, 8, pool)?, key(data, 296, pool)?]),
        DexKind::RaydiumAmmV4 => market_closure(bank, data, pool, mints, &mut fields)?,
        DexKind::MeteoraDlmm => {
            let oracle = pda(program, &[b"oracle", pool.as_ref()], pool)?;
            if oracle != key(data, 552, pool)? {
                return Err(QuoteError::InvalidAccount(pool));
            }
            fields.require([oracle]);
            if include_rolling {
                let active = i32::from_le_bytes(field(data, 76, pool)?).div_euclid(70);
                let bitmap = pda(program, &[b"bitmap", pool.as_ref()], pool)?;
                if [active - 1, active, active + 1]
                    .into_iter()
                    .any(|index| !(-512..512).contains(&index))
                {
                    required_bitmap(
                        bank,
                        program,
                        pool,
                        bitmap,
                        1576,
                        [80, 111, 124, 113, 55, 237, 18, 5],
                        &mut fields,
                    )?;
                }
                let window = dex::meteora_dlmm::watched_bin_array_window(bank, pool)?;
                for (position, address) in window.into_iter().enumerate() {
                    if let Some(address) = address {
                        fields.rolling_pages.push(address);
                        if position == 1 {
                            fields.require([address]);
                        } else {
                            fields.watch([address]);
                        }
                    }
                }
            }
        }
    }
    Ok(fields.finish(pool, dex, mints, vaults))
}

fn required_bitmap(
    bank: &Bank,
    program: Pubkey,
    pool: Pubkey,
    bitmap: Pubkey,
    length: usize,
    discriminator: [u8; 8],
    fields: &mut PlanFields,
) -> Result<(), QuoteError> {
    fields.require([bitmap]);
    // The header-only planning pass may precede the full bank read.
    if let Some(row) = bank.get(&bitmap)
        && (row.owner != program
            || row.executable
            || row.data.len() != length
            || !row.data.starts_with(&discriminator)
            || key(&row.data, 8, bitmap)? != pool)
    {
        return Err(QuoteError::InvalidAccount(bitmap));
    }
    Ok(())
}

type MintPair = [Pubkey; 2];
type CandidatePools = BTreeMap<Pubkey, BTreeSet<MintPair>>;

fn market_lookup_pairs(pairs: &BTreeSet<MintPair>) -> BTreeSet<MintPair> {
    let mut markets = pairs.clone();
    for token in pairs.iter().copied().filter_map(token_in_base_market) {
        markets.extend([WSOL, USDC, USDT].map(|base| ordered_pair(base, token)));
        markets.extend([ordered_pair(WSOL, USDC), ordered_pair(WSOL, USDT)]);
    }
    markets
}

async fn discover(
    rpc: &Rpc,
    seeds: &[Pubkey],
    pairs: &[MintPair],
    pump_program_accounts_rps: NonZeroU32,
) -> Result<CandidatePools, IndexError> {
    let pairs: BTreeSet<_> = pairs
        .iter()
        .filter(|&&[a, b]| a != b && !contains_excluded_mint([a, b]))
        .map(|&[a, b]| ordered_pair(a, b))
        .collect();
    let mut candidates = if pairs.is_empty() {
        BTreeMap::new()
    } else {
        match shortlist_pool_addresses(&market_lookup_pairs(&pairs)).await {
            Ok(candidates) => candidates,
            Err(error) if !seeds.is_empty() => {
                eprintln!("pool discovery using configured seeds: {error}");
                BTreeMap::new()
            }
            Err(error) => return Err(error.into()),
        }
    };
    let spacing =
        Duration::from_nanos(1_000_000_000_u64.div_ceil(pump_program_accounts_rps.get().into()));
    let mut next = Instant::now();
    'pairs: for pair @ [a, b] in pairs {
        for (base, quote) in [(a, b), (b, a)] {
            sleep_until(next).await;
            next = Instant::now() + spacing;
            // Both mint filters are ANDed by RPC. PumpSwap stores both token orders.
            match rpc
                .discover_accounts(dex::pumpswap::PROGRAM_ID, None, &[(43, base), (75, quote)])
                .await
            {
                Ok(read) => {
                    for address in read.addresses {
                        candidates.entry(address).or_default().insert(pair);
                    }
                }
                Err(error) => {
                    eprintln!("PumpSwap program accounts for {a}/{b}: {error}");
                    if matches!(error, NetworkError::Http("rate limited")) {
                        break 'pairs;
                    }
                }
            }
        }
    }
    // Explicit seeds do not depend on third-party market labels or mint hints.
    candidates.extend(seeds.iter().map(|&address| (address, BTreeSet::new())));
    Ok(candidates)
}

async fn read_bank(rpc: &Rpc, keys: &[Pubkey], min: Option<u64>) -> Result<Arc<Bank>, IndexError> {
    if keys.len() > ACCOUNT_BATCH_LIMIT {
        return Err(IndexError::TooWide);
    }
    let read = rpc.get_multiple_accounts(keys, min).await?;
    let bank = Arc::new(Bank::new(
        read.slot,
        keys.iter()
            .copied()
            .zip(read.rows)
            .filter_map(|(key, row)| row.map(|account| (key, account))),
    ));
    if keys.contains(&CLOCK) {
        let clock = bank.clock().ok_or(QuoteError::MissingAccount(CLOCK))?;
        if clock.slot != bank.slot() {
            return Err(IndexError::ClockMismatch {
                bank: bank.slot(),
                clock: clock.slot,
            });
        }
    }
    Ok(bank)
}

fn verify_plan(bank: &Bank, plan: &PoolPlan, keys: &[Pubkey]) -> Result<(), IndexError> {
    if !plan.watch.iter().all(|key| keys.binary_search(key).is_ok()) {
        return Err(IndexError::DependenciesChanged);
    }
    for &key in &plan.required {
        if bank.get(&key).is_none() {
            return Err(QuoteError::MissingAccount(key).into());
        }
    }
    Ok(())
}

async fn finish_pool(
    rpc: &Rpc,
    mut plan: PoolPlan,
    mut bank: Arc<Bank>,
    mut keys: Vec<Pubkey>,
) -> Result<IndexedPool, IndexError> {
    for _ in 0..PLAN_READ_LIMIT {
        plan = pool_plan(&bank, plan.address)?;
        match verify_plan(&bank, &plan, &keys) {
            Ok(()) => return Ok(indexed_pool(plan, bank)),
            Err(IndexError::DependenciesChanged) => {
                keys = with_clock(plan.watch.iter().copied());
                bank = read_bank(rpc, &keys, Some(bank.slot())).await?;
            }
            Err(other) => return Err(other),
        }
    }
    Err(IndexError::DependenciesChanged)
}

struct RatedPool {
    reserves: [u64; 2],
    spot: [f64; 2],
    both_directions_observed: bool,
}

fn rate(pool: &IndexedPool) -> Result<RatedPool, QuoteError> {
    let plan = &pool.plan;
    let bank = &pool.bank;
    let [mint_a, mint_b] = plan.mints;
    let [a, b] = dex::check_pair(bank, &mint_a, &mint_b)?;
    let reserves = [
        token_vault_amount(bank, &plan.vaults[0], &mint_a, &a.program, None)?,
        token_vault_amount(bank, &plan.vaults[1], &mint_b, &b.program, None)?,
    ];
    if reserves.contains(&0) {
        return Err(QuoteError::InsufficientLiquidity);
    }
    let mut both_directions_observed = true;
    let mut spot = [0.0; 2];
    for (side, mint) in [mint_a, mint_b].into_iter().enumerate() {
        spot[side] = match pool_spot(bank, plan.dex, plan.address, mint) {
            Ok(rate) => rate,
            Err(QuoteError::MissingAccount(address))
                if plan.dex == DexKind::MeteoraDlmm
                    && address != CLOCK
                    && plan.watch.contains(&address)
                    && !plan.required.contains(&address) =>
            {
                // A missing adjacent array cannot bar pool admission. This
                // fallback is only for depth ranking, never a quote or fee.
                both_directions_observed = false;
                reserves[1 - side] as f64 / reserves[side] as f64
            }
            Err(error) => return Err(error),
        };
    }
    Ok(RatedPool {
        reserves,
        spot,
        both_directions_observed,
    })
}

fn indexed_pool(plan: PoolPlan, bank: Arc<Bank>) -> IndexedPool {
    let state = PoolState {
        address: plan.address,
        dex: plan.dex,
        mints: plan.mints,
        dependencies: plan
            .watch
            .iter()
            .copied()
            .filter(|key| *key != CLOCK)
            .collect(),
    };
    let entry = PoolEntry {
        state,
        sol_depth_lamports: 0,
        swap_fee_bps: 0,
    };
    IndexedPool { entry, bank, plan }
}

fn with_clock(keys: impl Iterator<Item = Pubkey>) -> Vec<Pubkey> {
    let mut set: BTreeSet<_> = keys.collect();
    set.insert(CLOCK);
    set.into_iter().collect()
}

/// Obtain fresh finalized account banks for the configured universe and
/// retain only sufficiently deep routes reachable from WSOL.
pub async fn refresh(
    rpc: &Rpc,
    store: &StateStore,
    seeds: &[Pubkey],
    active_pairs: &[[Pubkey; 2]],
    min_sol_depth: u64,
) -> Result<IndexSnapshot, IndexError> {
    refresh_with_discovery_rate(
        rpc,
        store,
        seeds,
        active_pairs,
        min_sol_depth,
        DEFAULT_PUMP_PROGRAM_ACCOUNTS_RPS,
        None,
    )
    .await
}

pub(crate) async fn refresh_with_discovery_rate(
    rpc: &Rpc,
    store: &StateStore,
    seeds: &[Pubkey],
    active_pairs: &[MintPair],
    min_sol_depth: u64,
    pump_program_accounts_rps: NonZeroU32,
    max_active_pools: Option<usize>,
) -> Result<IndexSnapshot, IndexError> {
    refresh_with_discovery_fee_cap(
        rpc,
        store,
        seeds,
        active_pairs,
        min_sol_depth,
        pump_program_accounts_rps,
        max_active_pools,
        None,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "keeps discovery limits explicit at startup and rescan callers"
)]
pub(crate) async fn refresh_with_discovery_fee_cap(
    rpc: &Rpc,
    store: &StateStore,
    seeds: &[Pubkey],
    active_pairs: &[MintPair],
    min_sol_depth: u64,
    pump_program_accounts_rps: NonZeroU32,
    max_active_pools: Option<usize>,
    max_pool_fee_bps: Option<u16>,
) -> Result<IndexSnapshot, IndexError> {
    refresh_with_route_policy(
        rpc,
        store,
        seeds,
        active_pairs,
        min_sol_depth,
        pump_program_accounts_rps,
        max_active_pools,
        max_pool_fee_bps,
        true,
        &[],
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "keeps discovery limits and route policy explicit at startup and rescan"
)]
pub(crate) async fn refresh_with_route_policy(
    rpc: &Rpc,
    store: &StateStore,
    seeds: &[Pubkey],
    active_pairs: &[MintPair],
    min_sol_depth: u64,
    pump_program_accounts_rps: NonZeroU32,
    max_active_pools: Option<usize>,
    max_pool_fee_bps: Option<u16>,
    stablecoin_bridges_only: bool,
    two_pool_excluded_mints: &[Pubkey],
) -> Result<IndexSnapshot, IndexError> {
    let candidates = discover(rpc, seeds, active_pairs, pump_program_accounts_rps).await?;
    let addresses: Vec<_> = candidates.keys().copied().collect();
    let mut pools = HashMap::new();
    let mut rejected = Vec::new();
    let mut unsupported_program_pools = Vec::new();
    for group in addresses.chunks(ACCOUNT_BATCH_LIMIT) {
        let headers = read_bank(rpc, group, None).await?;
        let mut plans = Vec::with_capacity(group.len());
        for &address in group {
            if let Some(header) = headers.get(&address)
                && DexKind::from_program(header.owner).is_err()
            {
                unsupported_program_pools.push((address, header.owner));
                continue;
            }
            match pool_plan(&headers, address) {
                Ok(plan) if contains_excluded_mint(plan.mints) => rejected.push(RejectedPool {
                    address,
                    reason: "pool contains an excluded major mint".into(),
                }),
                Ok(plan)
                    if candidates[&address].is_empty()
                        || candidates[&address]
                            .contains(&ordered_pair(plan.mints[0], plan.mints[1])) =>
                {
                    plans.push(plan)
                }
                Ok(_) => rejected.push(RejectedPool {
                    address,
                    reason: "candidate mints do not match the shortlist".into(),
                }),
                Err(error) => rejected.push(RejectedPool {
                    address,
                    reason: error.to_string(),
                }),
            }
        }
        let mut batch = Vec::new();
        let mut watch: BTreeSet<_> = [CLOCK].into();
        for plan in plans {
            let extra = plan.watch.iter().filter(|key| !watch.contains(key)).count();
            if !batch.is_empty() && watch.len() + extra > ACCOUNT_BATCH_LIMIT {
                read_pool_batch(
                    rpc,
                    &mut pools,
                    &mut rejected,
                    headers.slot(),
                    core::mem::take(&mut batch),
                    watch.into_iter().collect(),
                )
                .await?;
                watch = [CLOCK].into();
            }
            watch.extend(plan.watch.iter().copied());
            batch.push(plan);
        }
        if !batch.is_empty() {
            read_pool_batch(
                rpc,
                &mut pools,
                &mut rejected,
                headers.slot(),
                batch,
                watch.into_iter().collect(),
            )
            .await?;
        }
    }
    if !unsupported_program_pools.is_empty() {
        eprintln!(
            "pool discovery excluded {} candidates with unsupported program owners",
            unsupported_program_pools.len()
        );
    }

    if let Some(cap) = max_pool_fee_bps {
        pools.retain(|&address, pool| {
            let reason = match pool_fee_bps(&pool.bank, &pool.plan) {
                Ok(fee) if fee <= cap => return true,
                Ok(fee) => format!("verified DEX fee {fee} bps exceeds {cap} bps cap"),
                Err(error) => format!("unverified DEX fee against {cap} bps cap: {error}"),
            };
            rejected.push(RejectedPool { address, reason });
            false
        });
    }

    let mut rated = HashMap::new();
    pools.retain(|&address, pool| match rate(pool) {
        Ok(data) => {
            rated.insert(address, data);
            true
        }
        Err(error) => {
            rejected.push(RejectedPool {
                address,
                reason: error.to_string(),
            });
            false
        }
    });
    let mut reference = HashMap::new();
    for (&address, pool) in &pools {
        let Some(sol_side) = pool.plan.mints.iter().position(|&mint| mint == WSOL) else {
            continue;
        };
        let data = &rated[&address];
        let token = pool.plan.mints[1 - sol_side];
        // A lower conversion bound avoids ranking a pool highly because of
        // a directional skew. Select the deepest current SOL reserve.
        let sol_per_token = data.spot[1 - sol_side].min(data.spot[sol_side].recip());
        let rank = (data.reserves[sol_side], std::cmp::Reverse(address));
        let target = reference.entry(token).or_insert((rank, sol_per_token));
        if rank > target.0 {
            *target = (rank, sol_per_token);
        }
    }
    for (&address, pool) in &mut pools {
        let data = &rated[&address];
        let mut depth = u64::MAX;
        for (side, mint) in pool.plan.mints.into_iter().enumerate() {
            let value = if mint == WSOL {
                data.reserves[side]
            } else {
                reference.get(&mint).map_or(0, |(_, ratio)| {
                    (data.reserves[side] as f64 * ratio).floor() as u64
                })
            };
            depth = depth.min(value);
        }
        pool.entry.sol_depth_lamports = depth;
        // Direction-dependent fees are expressed as the effective one-way
        // round-trip wedge. A book spread only makes the bridge test stricter.
        let wedge = 1.0 - (data.spot[0] * data.spot[1]).sqrt();
        pool.entry.swap_fee_bps = if data.both_directions_observed {
            (wedge * 10_000.0 - 1e-8).ceil() as u16
        } else {
            u16::MAX
        };
    }
    let graph = RouteGraph::with_bridge_policy(
        pools.values().map(|pool| pool.entry.clone()),
        min_sol_depth,
        stablecoin_bridges_only,
    )?;
    pools.retain(|address, pool| {
        let eligible = !graph.routes_for_update(address).is_empty();
        if !eligible {
            let reason = if pool.entry.sol_depth_lamports < min_sol_depth {
                "below SOL depth"
            } else {
                "no WSOL route"
            };
            rejected.push(RejectedPool {
                address: *address,
                reason: reason.into(),
            });
        }
        eligible
    });
    if pools.is_empty() {
        return Err(IndexError::NoRoutes);
    }
    if let Some(limit) = max_active_pools.filter(|&limit| pools.len() > limit) {
        return Err(IndexError::TooManyActivePools {
            found: pools.len(),
            limit,
        });
    }
    // Keep discovery coverage intact; apply mint exclusions only to the execution graph.
    let graph = RouteGraph::with_route_policy(
        pools.values().map(|pool| pool.entry.clone()),
        min_sol_depth,
        stablecoin_bridges_only,
        two_pool_excluded_mints,
    )?;
    for pool in pools.values() {
        store.register_pool(pool.plan.required_state(), Arc::clone(&pool.bank))?;
    }
    let watch = with_clock(
        pools
            .values()
            .flat_map(|pool| pool.plan.watch.iter().copied()),
    );
    Ok(IndexSnapshot {
        graph,
        pools,
        watch,
        rejected,
        unsupported_program_pools,
    })
}

async fn read_pool_batch(
    rpc: &Rpc,
    pools: &mut HashMap<Pubkey, IndexedPool>,
    rejected: &mut Vec<RejectedPool>,
    header_slot: u64,
    plans: Vec<PoolPlan>,
    keys: Vec<Pubkey>,
) -> Result<(), IndexError> {
    let bank = read_bank(rpc, &keys, Some(header_slot)).await?;
    for plan in plans {
        let address = plan.address;
        match finish_pool(rpc, plan, Arc::clone(&bank), keys.clone()).await {
            Ok(pool) => {
                pools.insert(address, pool);
            }
            Err(error) => rejected.push(RejectedPool {
                address,
                reason: error.to_string(),
            }),
        }
    }
    Ok(())
}

/// Read the entire route closure as one finalized bank. No verified market
/// event can be overlaid by this function.
pub async fn route_bank(
    rpc: &Rpc,
    index: &IndexSnapshot,
    route: &Route,
    min_context_slot: Option<u64>,
) -> Result<Arc<Bank>, IndexError> {
    let mut plans = index.plans_for_route(route)?;
    let mut min = min_context_slot;
    for _ in 0..PLAN_READ_LIMIT {
        let keys = with_clock(plans.iter().flat_map(|plan| plan.watch.iter().copied()));
        let bank = read_bank(rpc, &keys, min).await?;
        plans = plans
            .iter()
            .map(|plan| pool_plan(&bank, plan.address))
            .collect::<Result<_, _>>()?;
        let mut changed = false;
        for (leg, plan) in route.legs().iter().zip(&plans) {
            if leg.dex != plan.dex
                || !plan.mints.contains(&leg.mint_in)
                || !plan.mints.contains(&leg.mint_out)
            {
                return Err(QuoteError::InvalidAccount(leg.pool).into());
            }
            match verify_plan(&bank, plan, &keys) {
                Ok(()) => {}
                Err(IndexError::DependenciesChanged) => changed = true,
                Err(error) => return Err(error),
            }
        }
        if !changed {
            for plan in &plans {
                if plan.dex == DexKind::RaydiumClmm {
                    dex::raydium_clmm::warm_tick_addresses(&bank, plan.address)?;
                }
            }
            return Ok(bank);
        }
        min = Some(bank.slot());
    }
    Err(IndexError::DependenciesChanged)
}


