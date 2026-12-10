use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{
    sync::{mpsc, watch},
    time::{MissedTickBehavior, interval_at},
};

use crate::{
    config::Settings,
    dex::{self, DexKind},
    router::graph::WSOL,
    state::{Account, AccountCell, AccountVersion, Bank, Pubkey, StateStore},
};

use super::{
    indexer::{self, IndexSnapshot},
    laserstream::{self, StreamEvent},
    maintenance::{self, SetupSnapshot},
    rpc::{ACCOUNT_BATCH_LIMIT, Rpc},
};

type AnyError = Box<dyn std::error::Error + Send + Sync>;
const CLASSIC: Pubkey = solana_pubkey::pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

#[derive(Serialize)]
pub struct Observation {
    pub startup_ms: u64,
    pub first_account_ms: Option<u64>,
    pub first_slot_ms: Option<u64>,
    pub highest_stream_slot: Option<u64>,
    pub updates: u64,
    pub watch_addresses: usize,
    pub active_pools: usize,
    pub replans: u64,
    pub backfills_dropped: u64,
    pub stalls: u64,
    pub wallet_slot: u64,
    pub native_balance_lamports: u64,
    pub wsol_balance_lamports: Option<u64>,
    pub existing_token_accounts: usize,
    pub missing_token_accounts: usize,
    pub configured_alt: bool,
    pub active_alt_addresses: Option<usize>,
    pub balance_above_native_reserve: bool,
    pub dry_run: bool,
    pub rpc_requests_started: u64,
    pub laserstream_usage: laserstream::StreamUsage,
    pub ready_within_five_seconds: bool,
}

struct WalletRead {
    slot: u64,
    native: u64,
    wsol: Option<u64>,
    existing: usize,
    missing: usize,
    active_alt_addresses: Option<usize>,
}

async fn wallet_read(
    rpc: &Rpc,
    payer: Pubkey,
    alt: Option<Pubkey>,
    index: &IndexSnapshot,
) -> Result<WalletRead, AnyError> {
    let wsol_ata = maintenance::canonical_ata(payer, WSOL, CLASSIC)?;
    let requested: Vec<_> = [payer, wsol_ata].into_iter().chain(alt).collect();
    let balances = rpc.get_multiple_accounts(&requested, None).await?;
    let wallet_slot = balances.slot;
    let snapshot = SetupSnapshot::from_rpc(wallet_slot, &requested, balances.rows)?;
    let payer_status = maintenance::payer_status(&snapshot, payer)?;
    let active_alt_addresses = alt
        .map(|address| maintenance::lookup_table_status(&snapshot, address, payer))
        .transpose()?
        .flatten()
        .map(|table| table.active_addresses().len());
    let mut mints: HashMap<Pubkey, Pubkey> = HashMap::new();
    for selected in index.pools.values() {
        for mint in selected.entry.state.mints {
            if mint != WSOL {
                let info = crate::dex::check_mint(&selected.bank, &mint)?;
                mints.insert(mint, info.program);
            }
        }
    }
    let mut existing = usize::from(payer_status.wsol.balance.is_some());
    let mut missing = 1 - existing;
    let mut ordered: Vec<_> = mints.into_iter().collect();
    ordered.sort_unstable_by_key(|(mint, _)| *mint);
    for group in ordered.chunks(ACCOUNT_BATCH_LIMIT / 2) {
        let mut keys = Vec::with_capacity(group.len() * 2);
        for &(mint, program) in group {
            keys.extend([mint, maintenance::canonical_ata(payer, mint, program)?]);
        }
        let accounts = rpc.get_multiple_accounts(&keys, Some(wallet_slot)).await?;
        let snapshot = SetupSnapshot::from_rpc(accounts.slot, &keys, accounts.rows)?;
        for &(mint, _) in group {
            if maintenance::ata_status(&snapshot, payer, mint)?
                .balance
                .is_some()
            {
                existing += 1;
            } else {
                missing += 1;
            }
        }
    }
    Ok(WalletRead {
        slot: wallet_slot,
        native: payer_status.native_lamports,
        wsol: payer_status.wsol.balance,
        existing,
        missing,
        active_alt_addresses,
    })
}

pub(crate) type Plans = HashMap<Pubkey, (u64, Vec<Pubkey>)>;

pub(crate) fn plans(index: &IndexSnapshot) -> Plans {
    index
        .pools
        .iter()
        .map(|(&address, selected)| {
            (
                address,
                (selected.bank.slot(), selected.plan.watch.to_vec()),
            )
        })
        .collect()
}

pub(crate) fn watched(plans: &Plans) -> Vec<Pubkey> {
    plans
        .iter()
        .flat_map(|(&pool, (_, accounts))| std::iter::once(pool).chain(accounts.iter().copied()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Update the subscription after publishing the newest stream version.
/// The returned keys need background backfill; this header-only bank is
/// never used as a quote or execution snapshot.
pub(crate) fn apply_pool_header(
    plans: &mut Plans,
    address: Pubkey,
    slot: u64,
    account: Account,
) -> Option<Vec<Pubkey>> {
    apply_pool_header_with_bitmap(plans, address, slot, account, |_| None)
}

/// The bitmap is used to subscribe to initialized pages, not to attest a
/// quote bank. Newly subscribed pages still require normal stream coverage.
pub(super) fn apply_pool_header_with_bitmap(
    plans: &mut Plans,
    address: Pubkey,
    slot: u64,
    account: Account,
    lookup: impl FnOnce(&Pubkey) -> Option<Account>,
) -> Option<Vec<Pubkey>> {
    let (previous_slot, previous) = plans.get_mut(&address)?;
    if slot < *previous_slot {
        return None;
    }
    let bitmap_seed = match DexKind::from_program(account.owner).ok()? {
        DexKind::RaydiumClmm => Some(b"pool_tick_array_bitmap_extension".as_slice()),
        DexKind::MeteoraDlmm => Some(b"bitmap".as_slice()),
        _ => None,
    };
    let bitmap = bitmap_seed.and_then(|seed| {
        let key = Pubkey::try_find_program_address(&[seed, address.as_ref()], &account.owner)?.0;
        let row = lookup(&key)?;
        Some((key, row))
    });
    let head = Bank::new(slot, std::iter::once((address, account)).chain(bitmap));
    let plan = match indexer::pool_plan(&head, address) {
        Ok(plan) => plan,
        Err(dex::QuoteError::Unsupported(dex::orca_whirlpool::ADAPTIVE_FEE_UNSUPPORTED)) => {
            *previous_slot = slot;
            if previous.is_empty() {
                return None;
            }
            // Keep the header and its slot watermark, dropping dependencies and routes.
            previous.clear();
            println!("{}", serde_json::json!({
                "stage": "POOL_EXCLUDED", "pool": address.to_string(), "slot": slot,
                "reason": dex::orca_whirlpool::ADAPTIVE_FEE_UNSUPPORTED
            }));
            return Some(Vec::new());
        }
        Err(_) => return None,
    };
    // An AMM v4 pool header alone cannot reconstruct its OpenBook market
    // closure. Replan only the moving TickArray and BinArray windows here.
    if !plan.has_rolling_arrays() {
        return None;
    }
    *previous_slot = slot;
    if plan.watch.as_slice() == previous.as_slice() {
        return None;
    }
    let missing = plan
        .watch
        .iter()
        .copied()
        .filter(|key| !previous.contains(key))
        .collect();
    *previous = plan.watch;
    Some(missing)
}

pub(super) fn rolling_bitmap_pool(account: &Account) -> Option<Pubkey> {
    let discriminator = match account.owner {
        dex::raydium_clmm::PROGRAM_ID => [60, 150, 36, 219, 97, 128, 139, 153],
        dex::meteora_dlmm::PROGRAM_ID => [80, 111, 124, 113, 55, 237, 18, 5],
        _ => return None,
    };
    if account.executable || !account.data.starts_with(&discriminator) {
        return None;
    }
    let bytes = account.data.get(8..40)?.try_into().ok()?;
    Some(Pubkey::new_from_array(bytes))
}

fn lookup(store: &StateStore, watch: &[Pubkey]) -> HashMap<Pubkey, Arc<AccountCell>> {
    watch
        .iter()
        .map(|&address| (address, store.bind_account(address)))
        .collect()
}

struct Backfill {
    min_context: u64,
    addresses: Vec<Pubkey>,
}

async fn backfill_worker(
    rpc: Arc<Rpc>,
    store: Arc<StateStore>,
    mut requests: mpsc::Receiver<Backfill>,
) {
    while let Some(Backfill {
        mut min_context,
        addresses,
    }) = requests.recv().await
    {
        let mut keys: BTreeSet<_> = addresses.into_iter().collect();
        while let Ok(next) = requests.try_recv() {
            min_context = min_context.max(next.min_context);
            keys.extend(next.addresses);
        }
        let keys: Vec<_> = keys.into_iter().collect();
        for keys in keys.chunks(ACCOUNT_BATCH_LIMIT) {
            match rpc.get_processed_accounts(keys).await {
                Ok(read) if read.slot >= min_context => {
                    for (&address, account) in keys.iter().zip(read.rows) {
                        store.bind_account(address).publish(AccountVersion {
                            slot: read.slot,
                            write_version: None,
                            account,
                        });
                    }
                }
                Ok(_) => eprintln!("{{\"event\":\"BACKFILL_CONTEXT_BEHIND\"}}"),
                Err(error) => eprintln!("backfill: {error}"),
            }
        }
    }
}

/// Observe exercises the live market setup without any signing or sending capability.
pub async fn observe(settings: Settings, duration: Duration) -> Result<Observation, AnyError> {
    let started = Instant::now();
    let deadline = started
        .checked_add(duration)
        .ok_or("invalid observation duration")?;
    let rpc = Arc::new(Rpc::new(&settings.rpc_endpoint)?);
    let store = Arc::new(StateStore::default());
    let first_pairs = if settings.pool_seeds.is_empty() {
        settings.active_pairs.as_slice()
    } else {
        &[]
    };
    let (index, blockhash) = tokio::try_join!(
        async {
            indexer::refresh_with_discovery_fee_cap(
                &rpc,
                &store,
                &settings.pool_seeds,
                first_pairs,
                settings.min_sol_depth_lamports,
                settings.pump_program_accounts_rps,
                settings.max_active_pools,
                settings.max_discovery_swap_fee_bps,
            )
            .await
            .map_err(AnyError::from)
        },
        async { rpc.latest_blockhash().await.map_err(AnyError::from) },
    )?;
    store.set_blockhash(blockhash);

    let mut active_plans = plans(&index);
    let mut addresses = watched(&active_plans);
    if addresses.is_empty() {
        return Err("no eligible pool dependencies; LaserStream will not start".into());
    }
    let mut cells = lookup(&store, &addresses);
    let (watch_tx, watch_rx) = watch::channel(Arc::<[Pubkey]>::from(addresses.clone()));
    let (events_tx, mut events) = mpsc::channel(1024);
    let usage = Arc::new(laserstream::StreamMetrics::default());
    let mut stream = tokio::spawn(laserstream::run_metered(
        settings.stream,
        watch_rx,
        events_tx,
        Arc::clone(&usage),
    ));
    let (backfill_tx, backfill_rx) = mpsc::channel(64);
    let backfill = tokio::spawn(backfill_worker(rpc.clone(), store.clone(), backfill_rx));

    let hash_rpc = rpc.clone();
    let hash_store = store.clone();
    let blockhash_interval = settings.blockhash_interval;
    let hashes = tokio::spawn(async move {
        let mut ticker = interval_at(
            tokio::time::Instant::now() + blockhash_interval,
            blockhash_interval,
        );
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match hash_rpc.latest_blockhash().await {
                Ok(value) => hash_store.set_blockhash(value),
                Err(error) => eprintln!("blockhash refresh: {error}"),
            }
        }
    });

    let refresh_rpc = rpc.clone();
    let refresh_store = store.clone();
    let (index_tx, mut index_rx) = mpsc::channel(1);
    let refresher = tokio::spawn(async move {
        let mut ticker = interval_at(
            tokio::time::Instant::now() + settings.index_refresh,
            settings.index_refresh,
        );
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match indexer::refresh_with_discovery_fee_cap(
                &refresh_rpc,
                &refresh_store,
                &settings.pool_seeds,
                &settings.active_pairs,
                settings.min_sol_depth_lamports,
                settings.pump_program_accounts_rps,
                settings.max_active_pools,
                settings.max_discovery_swap_fee_bps,
            )
            .await
            {
                Ok(index) => {
                    if index_tx.send(index).await.is_err() {
                        break;
                    }
                }
                Err(error) => eprintln!("pool index refresh: {error}"),
            }
        }
    });

    let result: Result<Observation, AnyError> = async {
        let wallet = wallet_read(&rpc, settings.payer, settings.alt, &index).await?;
        let startup_ms = started.elapsed().as_millis() as u64;
        let end = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::pin!(end);
        let mut report = Observation { startup_ms, first_account_ms: None, first_slot_ms: None,
            highest_stream_slot: None, updates: 0, watch_addresses: addresses.len(), active_pools: active_plans.values().filter(|(_, keys)| !keys.is_empty()).count(),
            replans: 0, backfills_dropped: 0, stalls: 0, wallet_slot: wallet.slot, native_balance_lamports: wallet.native,
            wsol_balance_lamports: wallet.wsol, existing_token_accounts: wallet.existing, missing_token_accounts: wallet.missing,
            configured_alt: settings.alt.is_some(), active_alt_addresses: wallet.active_alt_addresses, balance_above_native_reserve: wallet.native > settings.native_reserve_lamports,
            dry_run: true, rpc_requests_started: 0, laserstream_usage: Default::default(), ready_within_five_seconds: false };
        loop {
            tokio::select! {
                _ = &mut end => break,
                _ = tokio::signal::ctrl_c() => break,
                done = &mut stream => {
                    done??;
                    return Err("LaserStream ended before observation deadline".into());
                }
                Some(next) = index_rx.recv() => {
                    let mut next_plans = plans(&next);
                    for (pool, (slot, addresses)) in &mut next_plans {
                        if let Some((latest, newer)) = active_plans.get(pool)
                            && latest >= slot {
                            *slot = *latest; *addresses = newer.clone();
                        }
                    }
                    let next_addresses = watched(&next_plans);
                    if !next_addresses.is_empty() {
                        active_plans = next_plans;
                        addresses = next_addresses;
                        cells = lookup(&store, &addresses);
                        watch_tx.send_replace(addresses.clone().into());
                    }
                }
                Some(event) = events.recv() => match event {
                    StreamEvent::Account { address, slot, write_version, account, received_at, .. } => {
                        let Some(cell) = cells.get(&address) else { continue; };
                        cell.publish(AccountVersion { slot, write_version: Some(write_version), account: account.clone() });
                        let observed = cell.load().is_some_and(|row| row.slot == slot && row.write_version == Some(write_version));
                        if !observed { continue; }
                        report.updates += 1;
                        report.first_account_ms.get_or_insert(received_at.saturating_duration_since(started).as_millis() as u64);
                        let replan = account.and_then(|account| apply_pool_header(&mut active_plans, address, slot, account));
                        if let Some(missing) = replan {
                            report.replans += 1;
                            addresses = watched(&active_plans);
                            cells = lookup(&store, &addresses);
                            watch_tx.send_replace(addresses.clone().into());
                            if !missing.is_empty() && backfill_tx.try_send(Backfill { min_context: slot, addresses: missing }).is_err() {
                                report.backfills_dropped += 1;
                            }
                        }
                    }
                    StreamEvent::Slot { slot, received_at, status: laserstream::SlotStatus::SlotProcessed, .. } => {
                        report.first_slot_ms.get_or_insert(received_at.saturating_duration_since(started).as_millis() as u64);
                        report.highest_stream_slot = Some(report.highest_stream_slot.map_or(slot, |seen| seen.max(slot)));
                    }
                    StreamEvent::Slot { .. } | StreamEvent::WatchApplied { .. } => {}
                    StreamEvent::Stalled { .. } => { report.stalls += 1; }
                }
            }
        }
        report.active_pools = active_plans.values().filter(|(_, keys)| !keys.is_empty()).count();
        report.watch_addresses = addresses.len();
        report.rpc_requests_started = rpc.requests_started();
        report.laserstream_usage = usage.snapshot();
        report.ready_within_five_seconds = startup_ms <= 5_000
            && report.first_account_ms.is_some_and(|value| value <= 5_000)
            && report.first_slot_ms.is_some_and(|value| value <= 5_000);
        Ok(report)
    }.await;
    stream.abort();
    backfill.abort();
    hashes.abort();
    refresher.abort();
    result
}


#[cfg(test)]
mod orca_admission_tests {
    use super::*;
    const TICK_SPACING: u16 = 64;
    const ADAPTIVE_TIER: u16 = 32_768;

    // Orca's public Whirlpool account layout. Use distinct dummy keys for the
    // config, mints and vaults; all quantities are synthetic, at tick zero.
    fn whirlpool_header(fee_tier_index: u16) -> Account {
        let mut data = vec![0; 653];
        data[..8].copy_from_slice(&[63, 149, 209, 12, 225, 128, 99, 9]);
        data[8..40].fill(1); // whirlpools_config
        data[41..43].copy_from_slice(&TICK_SPACING.to_le_bytes());
        data[43..45].copy_from_slice(&fee_tier_index.to_le_bytes());
        data[45..47].copy_from_slice(&3_000_u16.to_le_bytes()); // fee_rate
        data[49..65].copy_from_slice(&1_000_000_u128.to_le_bytes()); // liquidity
        data[65..81].copy_from_slice(&(1_u128 << 64).to_le_bytes()); // sqrt_price Q64.64
        data[101..133].fill(2); // token_mint_a
        data[133..165].fill(3); // token_vault_a
        data[181..213].fill(4); // token_mint_b
        data[213..245].fill(5); // token_vault_b
        Account::new(dex::orca_whirlpool::PROGRAM_ID, data, 1, false)
    }

    #[test]
    fn fixed_and_adaptive_orca_tiers_in_discovery_and_execution_plans() {
        let pool = Pubkey::new_unique();
        let fixed = Bank::new(1, [(pool, whirlpool_header(TICK_SPACING))]);
        let adaptive = Bank::new(1, [(pool, whirlpool_header(ADAPTIVE_TIER))]);
        for plan in [indexer::pool_plan, indexer::execution_pool_plan] {
            assert!(plan(&fixed, pool).is_ok());
            assert!(matches!(
                plan(&adaptive, pool),
                Err(dex::QuoteError::Unsupported(dex::orca_whirlpool::ADAPTIVE_FEE_UNSUPPORTED))
            ));
        }
    }

    #[test]
    fn stream_replan_forgets_unsupported_routes_and_retains_the_slot_watermark() {
        let slot = 1;
        let pool = Pubkey::new_unique();
        let fixed_header = whirlpool_header(TICK_SPACING);
        let adaptive_header = whirlpool_header(ADAPTIVE_TIER);
        let fixed = Bank::new(slot, [(pool, fixed_header.clone())]);
        let original = indexer::pool_plan(&fixed, pool).unwrap();
        let mut plans = Plans::from([(pool, (slot, original.watch.clone()))]);
        assert_eq!(apply_pool_header(&mut plans, pool, slot + 2, adaptive_header), Some(Vec::new()));
        assert!(plans[&pool].1.is_empty());
        assert_eq!(watched(&plans), vec![pool]);
        assert!(apply_pool_header(&mut plans, pool, slot + 1, fixed_header.clone()).is_none());
        assert_eq!(plans[&pool].0, slot + 2);
        assert!(plans[&pool].1.is_empty());
        assert!(apply_pool_header(&mut plans, pool, slot + 3, fixed_header).is_some());
        assert_eq!(plans[&pool].1, original.watch);
    }
}
