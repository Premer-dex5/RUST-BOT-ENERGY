//! Explicit, bounded wallet maintenance used by the standalone prepare_wallet binary.
//! All market and wallet reads take place outside the trading engine.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use solana_address_lookup_table_interface::{
    instruction::extend_lookup_table,
    state::{LOOKUP_TABLE_MAX_ADDRESSES, LOOKUP_TABLE_META_SIZE},
};
use solana_instruction::Instruction;
use solana_keypair::read_keypair_file;
use solana_signature::Signature;
use solana_signer::Signer;
use thiserror::Error;
use tokio::time::{Instant, sleep, timeout_at};

use super::{
    NetworkError,
    indexer::{IndexError, IndexSnapshot, pool_fee_bps, refresh_with_discovery_fee_cap},
    maintenance::{
        ASSOCIATED_TOKEN, AtaStatus, CLASSIC_TOKEN, MAX_EXTEND_ADDRESSES, SLOT_HASHES, SetupBudget,
        SetupError, SetupMode, SetupOutcome, SetupPlan, WSOL_MINT, ata_status, canonical_ata,
        lookup_table_address, lookup_table_status, payer_status, plan_create_alt, plan_create_ata,
        plan_extend_alt, plan_wrap_wsol, recent_lookup_slots, wrap_wsol_instructions,
        wsol_shortfall,
    },
    rpc::{ACCOUNT_BATCH_LIMIT, Rpc},
    setup_transport::{
        RpcSetupRunner, SetupReconciliation, SetupRunError, quote_setup_instructions,
        reconcile_saved_receipt, refresh_snapshot, rent_quote, sync_parent,
    },
};
use crate::{
    config::Settings,
    dex::DexKind,
    state::{Pubkey, StateStore},
};

const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const FINALIZATION_DEADLINE: Duration = Duration::from_secs(90);
const MAX_WALLET_ALTS: usize = 4;

#[derive(Debug, Error)]
pub enum WalletPrepareError {
    #[error(transparent)]
    Network(#[from] NetworkError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error(transparent)]
    SetupRun(#[from] SetupRunError),
    #[error("wallet preparation is blocked: {0}")]
    Blocked(&'static str),
    #[error("wallet preparation file operation failed: {0}")]
    File(#[from] io::Error),
}

pub struct PrepareOptions {
    pub config: PathBuf,
    pub keypair: PathBuf,
    pub wsol_target: u64,
    pub alt_count: usize,
    pub alt_only: bool,
    pub execute: bool,
}

#[derive(Serialize)]
struct PlannedAta {
    mint: Pubkey,
    address: Pubkey,
    token_program: Pubkey,
    existing_balance: Option<u64>,
    finalized_slot: u64,
    rent_lamports: u64,
}

#[derive(Serialize)]
struct IndexedPoolCheck {
    address: Pubkey,
    mints: [Pubkey; 2],
    dex: DexKind,
    sol_depth_lamports: u64,
    swap_fee_bps: u16,
    verified_dex_fee_bps_ceil: Option<u16>,
    fee_evidence_error: Option<String>,
    slot: u64,
}

#[derive(Serialize)]
struct RejectedPoolCheck {
    address: Pubkey,
    reason: String,
}

#[derive(Serialize)]
struct PlanReport {
    mode: &'static str,
    payer: Pubkey,
    wallet_finalized_slot: u64,
    native_sol_lamports: u64,
    current_wsol_lamports: Option<u64>,
    target_wsol_lamports: u64,
    wrap_lamports: u64,
    native_reserve_lamports: u64,
    active_pools: usize,
    rejected_pools: usize,
    max_discovery_swap_fee_bps: Option<u16>,
    active_pool_details: Vec<IndexedPoolCheck>,
    rejected_pool_details: Vec<RejectedPoolCheck>,
    atas: Vec<PlannedAta>,
    ata_rent_lamports: u64,
    lookup_table: Pubkey,
    lookup_table_exists: bool,
    lookup_table_finalized_slot: u64,
    lookup_tables: Vec<PlannedAlt>,
    alt_only: bool,
    blocker: Option<&'static str>,
    alt_candidates: usize,
    alt_covered: usize,
    alt_selected: Vec<Pubkey>,
    alt_omitted: Vec<Pubkey>,
    alt_final_capacity: usize,
    alt_rent_top_up_lamports: u64,
    network_fees_lamports: u64,
    proposed_setup_transactions: usize,
    required_native_lamports: u64,
    shortfall_lamports: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct PreparationTable {
    payer: Pubkey,
    address: Pubkey,
    recent_slot: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TableDraft {
    Single(PreparationTable),
    Multiple(Vec<PreparationTable>),
}

#[derive(Serialize)]
struct PlannedAlt {
    address: String,
    exists: bool,
    finalized_slot: u64,
    already_allocated: usize,
    added: usize,
    final_count: usize,
    rent_top_up_lamports: u64,
}

struct TablePlan {
    table: PreparationTable,
    snapshot_slot: u64,
    allocated: Vec<Pubkey>,
    existing_lamports: u64,
    create: Option<SetupPlan>,
    extension: Vec<Pubkey>,
}

impl TablePlan {
    fn final_count(&self) -> usize {
        self.allocated.len() + self.extension.len()
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn public_table_draft(path: &Path) -> Result<Vec<PreparationTable>, WalletPrepareError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<TableDraft>(&bytes)
            .map(|draft| match draft {
                TableDraft::Single(draft) => vec![draft],
                TableDraft::Multiple(drafts) => drafts,
            })
            .map_err(|_| WalletPrepareError::Blocked("invalid saved lookup table draft")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), WalletPrepareError> {
    let temporary = sibling(path, &format!(".tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok::<(), io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result?;
    sync_parent(path)?;
    Ok(())
}

fn write_public_config(
    original: &str,
    payer: Pubkey,
    tables: &[Pubkey],
) -> Result<String, WalletPrepareError> {
    let (table, additional) = tables
        .split_first()
        .ok_or(WalletPrepareError::Blocked("no ALT was prepared"))?;
    let mut root: toml::Value =
        toml::from_str(original).map_err(|_| WalletPrepareError::Blocked("invalid live config"))?;
    let wallet = root
        .get_mut("wallet")
        .and_then(toml::Value::as_table_mut)
        .ok_or(WalletPrepareError::Blocked(
            "live config lacks a wallet table",
        ))?;
    wallet.insert("payer".into(), toml::Value::String(payer.to_string()));
    wallet.insert("alt".into(), toml::Value::String(table.to_string()));
    let has_additional = wallet.contains_key("additional_alts");
    let additional_value = toml::Value::Array(
        additional
            .iter()
            .map(|key| toml::Value::String(key.to_string()))
            .collect(),
    );
    if has_additional || !additional.is_empty() {
        wallet.insert("additional_alts".into(), additional_value.clone());
    }

    let mut edited = String::new();
    let mut in_wallet = false;
    for line in original.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_wallet = trimmed == "[wallet]";
        }
        let key = if in_wallet {
            trimmed.split_once('=').map(|(key, _)| key.trim_end())
        } else {
            None
        };
        let newline = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        match key {
            Some("payer") => edited.push_str(&format!("payer = \"{payer}\"{newline}")),
            Some("alt") => {
                edited.push_str(&format!("alt = \"{table}\"{newline}"));
                if !has_additional && !additional.is_empty() {
                    if newline.is_empty() {
                        edited.push('\n');
                    }
                    edited.push_str(&format!("additional_alts = {additional_value}{newline}"));
                }
            }
            Some("additional_alts") => {
                edited.push_str(&format!("additional_alts = {additional_value}{newline}"));
            }
            _ => edited.push_str(line),
        }
    }
    let actual = toml::from_str::<toml::Value>(&edited)
        .map_err(|_| WalletPrepareError::Blocked("edited live config is invalid"))?;
    if actual != root {
        return Err(WalletPrepareError::Blocked(
            "could not update only the public wallet addresses",
        ));
    }
    Ok(edited)
}

fn checked_total(values: impl IntoIterator<Item = u64>) -> Result<u64, WalletPrepareError> {
    values
        .into_iter()
        .try_fold(0_u64, |total, value| total.checked_add(value))
        .ok_or(SetupError::Arithmetic.into())
}

type CatalogAccounts = (BTreeMap<Pubkey, Pubkey>, Vec<Pubkey>);

fn catalog_accounts(
    index: &IndexSnapshot,
    payer: Pubkey,
) -> Result<CatalogAccounts, WalletPrepareError> {
    let mut mints = BTreeMap::from([(WSOL_MINT, CLASSIC_TOKEN)]);
    let mut programs = BTreeSet::from([CLASSIC_TOKEN, ASSOCIATED_TOKEN]);
    let mut candidates = BTreeMap::<Pubkey, (usize, usize, u64)>::new();
    for pool in index.pools.values() {
        let plan = &pool.plan;
        programs.insert(
            pool.bank
                .get(&plan.address)
                .ok_or(SetupError::MissingAccount(plan.address))?
                .owner,
        );
        for mint in plan.mints {
            let program = pool
                .bank
                .get(&mint)
                .ok_or(SetupError::MissingAccount(mint))?
                .owner;
            if mints
                .insert(mint, program)
                .is_some_and(|prior| prior != program)
            {
                return Err(SetupError::InvalidAccount(mint).into());
            }
            programs.insert(program);
        }
        for &address in &plan.watch {
            let score = candidates.entry(address).or_default();
            score.0 += usize::from(plan.required.contains(&address));
            score.1 += 1;
            score.2 = score.2.max(pool.entry.sol_depth_lamports);
        }
    }
    let mandatory: BTreeSet<_> = mints
        .iter()
        .map(|(&mint, &program)| canonical_ata(payer, mint, program))
        .chain(programs.into_iter().map(Ok))
        .collect::<Result<_, _>>()?;
    let mut market: Vec<_> = candidates.into_iter().collect();
    market.sort_unstable_by_key(|(address, score)| (Reverse(*score), *address));
    let keys = mandatory
        .iter()
        .copied()
        .chain(
            market
                .into_iter()
                .map(|(address, _score)| address)
                .filter(|key| !mandatory.contains(key)),
        )
        .collect();
    Ok((mints, keys))
}

fn table_selection(
    allocated: &[&[Pubkey]],
    candidates: &[Pubkey],
) -> (Vec<Vec<Pubkey>>, Vec<Pubkey>) {
    let mut seen: BTreeSet<_> = allocated
        .iter()
        .flat_map(|keys| keys.iter().copied())
        .collect();
    let mut remaining = candidates
        .iter()
        .copied()
        .filter(|address| seen.insert(*address));
    let extensions: Vec<_> = allocated
        .iter()
        .map(|keys| {
            remaining
                .by_ref()
                .take(LOOKUP_TABLE_MAX_ADDRESSES.saturating_sub(keys.len()))
                .collect()
        })
        .collect();
    (extensions, remaining.collect())
}

async fn table_plans(
    rpc: &Rpc,
    payer: Pubkey,
    configured: &[Pubkey],
    drafts: &[PreparationTable],
    count: usize,
    min_context: u64,
) -> Result<Vec<TablePlan>, WalletPrepareError> {
    if configured.len().max(drafts.len()) > count {
        return Err(WalletPrepareError::Blocked(
            "ALT count would discard a configured or drafted table",
        ));
    }
    let mut reserved: BTreeSet<_> = configured
        .iter()
        .copied()
        .chain(drafts.iter().map(|table| table.address))
        .collect();
    let mut tables = Vec::with_capacity(count);
    for index in 0..count {
        tables.push(
            table_plan(
                rpc,
                payer,
                configured.get(index).copied(),
                drafts.get(index).copied(),
                &mut reserved,
                min_context,
            )
            .await?,
        );
    }
    let addresses: BTreeSet<_> = tables.iter().map(|t| t.table.address).collect();
    if addresses.len() != count {
        return Err(WalletPrepareError::Blocked(
            "ALT addresses must be distinct",
        ));
    }
    Ok(tables)
}

async fn table_plan(
    rpc: &Rpc,
    payer: Pubkey,
    configured: Option<Pubkey>,
    draft: Option<PreparationTable>,
    reserved: &mut BTreeSet<Pubkey>,
    min_context: u64,
) -> Result<TablePlan, WalletPrepareError> {
    if draft.is_some_and(|draft| {
        draft.payer != payer || configured.is_some_and(|key| draft.address != key)
    }) {
        return Err(WalletPrepareError::Blocked(
            "saved ALT belongs to a different config or payer",
        ));
    }
    let proposal = configured
        .map(|address| PreparationTable {
            payer,
            address,
            recent_slot: None,
        })
        .or(draft);
    let first = proposal.map_or_else(
        || vec![payer, SLOT_HASHES],
        |table| vec![payer, SLOT_HASHES, table.address],
    );
    let mut snapshot = refresh_snapshot(rpc, &first, min_context).await?;
    let existing = match proposal {
        Some(table) => lookup_table_status(&snapshot, table.address, payer)?,
        None => None,
    };
    if let Some(existing) = existing {
        return Ok(TablePlan {
            table: proposal.expect("verified ALT"),
            snapshot_slot: snapshot.slot(),
            allocated: existing.allocated_addresses().to_vec(),
            existing_lamports: existing.lamports(),
            create: None,
            extension: Vec::new(),
        });
    }
    if configured.is_some() {
        return Err(WalletPrepareError::Blocked(
            "configured ALT is missing on chain",
        ));
    }
    if let Some(old) = proposal
        && let Some(slot) = old.recent_slot
    {
        match plan_create_alt(&snapshot, payer, slot) {
            Ok(plan) if plan.address() == old.address => {
                return Ok(TablePlan {
                    table: old,
                    snapshot_slot: snapshot.slot(),
                    allocated: Vec::new(),
                    existing_lamports: 0,
                    create: Some(plan),
                    extension: Vec::new(),
                });
            }
            Err(SetupError::InvalidCreateSlot) => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(WalletPrepareError::Blocked("saved ALT derivation differs")),
        }
    }
    // Duplicate recent slots yield duplicate PDAs for the same payer.
    // Exclude every configured and in-progress address before choosing a slot.
    let mut selected = None;
    for slot in recent_lookup_slots(&snapshot)? {
        let address = lookup_table_address(payer, slot);
        if reserved.insert(address) {
            selected = Some((slot, address));
            break;
        }
    }
    let (slot, address) = selected.ok_or(SetupError::InvalidCreateSlot)?;
    snapshot = refresh_snapshot(rpc, &[payer, SLOT_HASHES, address], snapshot.slot()).await?;
    Ok(TablePlan {
        table: PreparationTable {
            payer,
            address,
            recent_slot: Some(slot),
        },
        snapshot_slot: snapshot.slot(),
        allocated: Vec::new(),
        existing_lamports: 0,
        create: Some(plan_create_alt(&snapshot, payer, slot)?),
        extension: Vec::new(),
    })
}

async fn plan_atas(
    rpc: &Rpc,
    payer: Pubkey,
    mints: &BTreeMap<Pubkey, Pubkey>,
    min_context_slot: u64,
) -> Result<(Vec<PlannedAta>, Vec<SetupPlan>), WalletPrepareError> {
    let listed: Vec<_> = mints.iter().collect();
    let mut statuses = Vec::with_capacity(listed.len());
    let mut creations = Vec::new();
    let mut rents = BTreeMap::new();
    for group in listed.chunks((ACCOUNT_BATCH_LIMIT - 1) / 2) {
        let mut keys = BTreeSet::from([payer]);
        for &(&mint, &program) in group {
            keys.insert(mint);
            keys.insert(canonical_ata(payer, mint, program)?);
        }
        let snapshot =
            refresh_snapshot(rpc, &keys.into_iter().collect::<Vec<_>>(), min_context_slot).await?;
        for &(&mint, &program) in group {
            let AtaStatus {
                address,
                balance,
                token_program,
                ..
            } = ata_status(&snapshot, payer, mint)?;
            if program != token_program {
                return Err(SetupError::InvalidAccount(mint).into());
            }
            let rent_lamports = if balance.is_none() {
                let plan = plan_create_ata(&snapshot, payer, mint)?;
                let space = plan.required_rent_space();
                let rent = match rents.get(&space) {
                    Some(&rent) => rent,
                    None => {
                        let rent = rent_quote(rpc, space).await?;
                        if rent == 0 {
                            return Err(SetupError::MissingExpenseQuote.into());
                        }
                        rents.insert(space, rent);
                        rent
                    }
                };
                creations.push(plan);
                rent
            } else {
                0
            };
            statuses.push(PlannedAta {
                mint,
                address,
                token_program,
                existing_balance: balance,
                finalized_slot: snapshot.slot(),
                rent_lamports,
            });
        }
    }
    Ok((statuses, creations))
}

async fn run_step(
    runner: &mut RpcSetupRunner<'_>,
    plan: &SetupPlan,
) -> Result<u64, WalletPrepareError> {
    let SetupOutcome::Submitted { .. } = runner.run_plan(plan).await? else {
        return Err(WalletPrepareError::Blocked(
            "live preparation yielded a quote only",
        ));
    };
    let deadline = Instant::now() + FINALIZATION_DEADLINE;
    loop {
        let status = match timeout_at(deadline, runner.reconcile())
            .await
            .map_err(|_| {
                WalletPrepareError::Blocked(
                    "setup confirmation timed out; its receipt still blocks repeat",
                )
            })? {
            Ok(status) => status,
            Err(SetupRunError::Network(
                NetworkError::Http(_) | NetworkError::Rpc { code: -32016, .. },
            )) => SetupReconciliation::Pending,
            Err(error) => return Err(error.into()),
        };
        match status {
            SetupReconciliation::Finalized { slot, signature } => {
                eprintln!(
                    "SETUP_FINALIZED signature={} slot={slot} account={}",
                    Signature::from(signature),
                    plan.address()
                );
                return Ok(slot);
            }
            SetupReconciliation::Pending | SetupReconciliation::WaitingForAccount { .. } => {}
            SetupReconciliation::UnknownSubmission | SetupReconciliation::Idle => {
                return Err(WalletPrepareError::Blocked(
                    "setup submission status is unknown",
                ));
            }
        }
        timeout_at(deadline, sleep(Duration::from_secs(1)))
            .await
            .map_err(|_| {
                WalletPrepareError::Blocked(
                    "setup confirmation timed out; its receipt still blocks repeat",
                )
            })?;
    }
}

async fn await_tables_activation(
    rpc: &Rpc,
    payer: Pubkey,
    tables: &[Pubkey],
    min_slot: u64,
    required: &BTreeSet<Pubkey>,
) -> Result<u64, WalletPrepareError> {
    let deadline = Instant::now() + FINALIZATION_DEADLINE;
    loop {
        let snapshot = timeout_at(deadline, refresh_snapshot(rpc, tables, min_slot))
            .await
            .map_err(|_| WalletPrepareError::Blocked("ALT activation timed out"))??;
        let mut active = BTreeSet::new();
        let mut allocated = BTreeSet::new();
        let mut all_active = true;
        for &table in tables {
            let alt = lookup_table_status(&snapshot, table, payer)?
                .ok_or(SetupError::MissingAccount(table))?;
            active.extend(alt.active_addresses());
            allocated.extend(alt.allocated_addresses());
            all_active &= alt.active_addresses().len() == alt.allocated_addresses().len();
        }
        if !required.is_subset(&allocated) {
            return Err(WalletPrepareError::Blocked(
                "prepared ALT set is missing required addresses",
            ));
        }
        if all_active && required.is_subset(&active) {
            return Ok(snapshot.slot());
        }
        timeout_at(deadline, sleep(Duration::from_secs(1)))
            .await
            .map_err(|_| WalletPrepareError::Blocked("ALT activation timed out"))?;
    }
}

pub async fn prepare_wallet(options: PrepareOptions) -> Result<(), WalletPrepareError> {
    if options.wsol_target == 0 {
        return Err(WalletPrepareError::Blocked("invalid WSOL target"));
    }
    if !(1..=MAX_WALLET_ALTS).contains(&options.alt_count) {
        return Err(WalletPrepareError::Blocked(
            "ALT count must be between 1 and 4",
        ));
    }
    let config = fs::canonicalize(&options.config)?;
    let original = fs::read_to_string(&config)?;
    let settings = Settings::from_path(&config)?;
    if settings.dry_run {
        return Err(WalletPrepareError::Blocked(
            "point --config at the separate live configuration",
        ));
    }
    let payer = settings.payer;
    let rpc = Rpc::new(&settings.rpc_endpoint)?;
    let genesis: String = rpc.call("getGenesisHash", json!([])).await?;
    if genesis != MAINNET_GENESIS {
        return Err(WalletPrepareError::Blocked(
            "RPC endpoint is not Solana mainnet",
        ));
    }
    let lock = sibling(&config, ".prepare.lock");
    let pending = sibling(&config, ".prepare.pending.json");
    let draft_path = sibling(&config, ".prepare.alt.json");
    let _lock = if options.execute {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock)?;
        lock.try_lock()
            .map_err(|_| WalletPrepareError::Blocked("another wallet preparation is running"))?;
        reconcile_saved_receipt(&rpc, &pending, payer).await?;
        Some(lock)
    } else {
        None
    };
    let index = refresh_with_discovery_fee_cap(
        &rpc,
        &StateStore::default(),
        &settings.pool_seeds,
        &settings.active_pairs,
        settings.min_sol_depth_lamports,
        settings.pump_program_accounts_rps,
        settings.max_active_pools,
        settings.max_discovery_swap_fee_bps,
    )
    .await?;
    let (mints, mut ranked) = catalog_accounts(&index, payer)?;
    if let Some(router) = settings.cpi_router {
        ranked.retain(|key| *key != router.program);
        ranked.insert(0, router.program);
    }
    let market_slot = index
        .pools
        .values()
        .map(|pool| pool.bank.slot())
        .max()
        .unwrap_or_default();
    let wsol_ata = canonical_ata(payer, WSOL_MINT, CLASSIC_TOKEN)?;
    let wallet_snapshot = refresh_snapshot(&rpc, &[payer, wsol_ata], market_slot).await?;
    let wallet = payer_status(&wallet_snapshot, payer)?;
    let needed_wrap = wsol_shortfall(&wallet_snapshot, payer, options.wsol_target)?;
    let (atas, creates) = plan_atas(&rpc, payer, &mints, market_slot).await?;
    let configured: Vec<_> = settings
        .alt
        .into_iter()
        .chain(settings.additional_alts)
        .collect();
    if options.alt_only && configured.is_empty() {
        return Err(WalletPrepareError::Blocked(
            "ALT-only expansion needs an existing configured ALT",
        ));
    }
    let mut tables = table_plans(
        &rpc,
        payer,
        &configured,
        &public_table_draft(&draft_path)?,
        options.alt_count,
        market_slot,
    )
    .await?;
    let table_addresses: Vec<_> = tables.iter().map(|table| table.table.address).collect();
    let assigned: Vec<_> = tables
        .iter()
        .map(|table| table.allocated.as_slice())
        .collect();
    let (extensions, omitted) = table_selection(&assigned, &ranked);
    for (table, extension) in tables.iter_mut().zip(extensions) {
        table.extension = extension;
    }
    let blocker = if options.alt_only && (!creates.is_empty() || needed_wrap.is_some()) {
        Some("ALT-only requires every catalog ATA and the target WSOL to be already ready")
    } else if (options.alt_only || options.alt_count > 1) && !omitted.is_empty() {
        Some("requested ALT count cannot cover every catalog address")
    } else {
        None
    };
    let wrap = needed_wrap.filter(|_| !options.alt_only);
    let scheduled_atas = if options.alt_only {
        &[][..]
    } else {
        creates.as_slice()
    };
    let ata_rent = if options.alt_only {
        0
    } else {
        checked_total(atas.iter().map(|ata| ata.rent_lamports))?
    };
    let mut planned_tables = Vec::new();
    for table in &tables {
        let rent = rent_quote(&rpc, LOOKUP_TABLE_META_SIZE + 32 * table.final_count()).await?;
        if rent == 0 {
            return Err(SetupError::MissingExpenseQuote.into());
        }
        planned_tables.push(PlannedAlt {
            address: table.table.address.to_string(),
            exists: table.create.is_none(),
            finalized_slot: table.snapshot_slot,
            already_allocated: table.allocated.len(),
            added: table.extension.len(),
            final_count: table.final_count(),
            rent_top_up_lamports: rent.saturating_sub(table.existing_lamports),
        });
    }
    let alt_rent_top_up = checked_total(
        planned_tables
            .iter()
            .map(|table| table.rent_top_up_lamports),
    )?;
    let planned_instructions: Vec<Vec<Instruction>> = tables
        .iter()
        .filter_map(|table| table.create.as_ref())
        .chain(scheduled_atas.iter())
        .map(|plan| plan.instructions().to_vec())
        .chain(
            wrap.map(|lamports| wrap_wsol_instructions(payer, lamports))
                .transpose()?,
        )
        .chain(tables.iter().flat_map(|table| {
            table
                .extension
                .chunks(MAX_EXTEND_ADDRESSES)
                .map(move |batch| {
                    vec![extend_lookup_table(
                        table.table.address,
                        payer,
                        Some(payer),
                        batch.to_vec(),
                    )]
                })
        }))
        .collect();
    let mut fees = Vec::with_capacity(planned_instructions.len());
    if !planned_instructions.is_empty() {
        let blockhash = rpc.latest_blockhash().await?;
        // Every operation's wire message has precisely one payer signature.
        // Quote each exact message with no swap, priority fee or tip instruction.
        for message in &planned_instructions {
            fees.push(
                quote_setup_instructions(&rpc, payer, message, &blockhash, market_slot).await?,
            );
        }
    }
    let network_fees = checked_total(fees.iter().copied())?;
    let authorized_debit =
        checked_total([ata_rent, alt_rent_top_up, wrap.unwrap_or(0), network_fees])?;
    let required = checked_total([authorized_debit, settings.native_reserve_lamports])?;
    let shortfall = required.saturating_sub(wallet.native_lamports);
    let first = &tables[0];
    let alt_final_capacity = tables.iter().map(TablePlan::final_count).sum();
    let covered = ranked.len().saturating_sub(omitted.len());
    let omitted_set: BTreeSet<_> = omitted.iter().copied().collect();
    let covered_keys: BTreeSet<_> = ranked
        .iter()
        .copied()
        .filter(|key| !omitted_set.contains(key))
        .collect();
    let mut active_pool_details: Vec<_> = index
        .pools
        .values()
        .map(|pool| {
            let fee = pool_fee_bps(&pool.bank, &pool.plan);
            let (verified_dex_fee_bps_ceil, fee_evidence_error) = match fee {
                Ok(fee) => (Some(fee), None),
                Err(error) => (None, Some(error.to_string())),
            };
            IndexedPoolCheck {
                address: pool.plan.address,
                mints: pool.plan.mints,
                dex: pool.plan.dex,
                sol_depth_lamports: pool.entry.sol_depth_lamports,
                swap_fee_bps: pool.entry.swap_fee_bps,
                verified_dex_fee_bps_ceil,
                fee_evidence_error,
                slot: pool.bank.slot(),
            }
        })
        .collect();
    active_pool_details.sort_unstable_by_key(|pool| pool.address);
    let mut rejected_pool_details: Vec<_> = index
        .rejected
        .iter()
        .map(|pool| RejectedPoolCheck {
            address: pool.address,
            reason: pool.reason.clone(),
        })
        .collect();
    rejected_pool_details.sort_unstable_by_key(|pool| pool.address);
    let report = PlanReport {
        mode: if options.execute {
            "execute_preflight"
        } else {
            "read_only"
        },
        payer,
        wallet_finalized_slot: wallet.slot,
        native_sol_lamports: wallet.native_lamports,
        current_wsol_lamports: wallet.wsol.balance,
        target_wsol_lamports: options.wsol_target,
        wrap_lamports: wrap.unwrap_or(0),
        native_reserve_lamports: settings.native_reserve_lamports,
        active_pools: index.pools.len(),
        rejected_pools: index.rejected.len(),
        max_discovery_swap_fee_bps: settings.max_discovery_swap_fee_bps,
        active_pool_details,
        rejected_pool_details,
        atas,
        ata_rent_lamports: ata_rent,
        lookup_table: first.table.address,
        lookup_table_exists: first.create.is_none(),
        lookup_table_finalized_slot: first.snapshot_slot,
        lookup_tables: planned_tables,
        alt_only: options.alt_only,
        blocker,
        alt_candidates: ranked.len(),
        alt_covered: covered,
        alt_selected: tables
            .iter()
            .flat_map(|table| table.extension.iter().copied())
            .collect(),
        alt_omitted: omitted,
        alt_final_capacity,
        alt_rent_top_up_lamports: alt_rent_top_up,
        network_fees_lamports: network_fees,
        proposed_setup_transactions: fees.len(),
        required_native_lamports: required,
        shortfall_lamports: shortfall,
    };
    println!(
        "{}",
        serde_json::to_string(&report)
            .map_err(|_| WalletPrepareError::Blocked("cannot serialize preparation plan"))?
    );
    if !options.execute {
        return Ok(());
    }
    if let Some(reason) = blocker {
        return Err(WalletPrepareError::Blocked(reason));
    }
    if shortfall > 0 {
        return Err(WalletPrepareError::Blocked(
            "insufficient native SOL for the complete plan and reserve",
        ));
    }
    if fs::read_to_string(&config)? != original {
        return Err(WalletPrepareError::Blocked(
            "live config changed during preparation preflight",
        ));
    }
    let keypair = read_keypair_file(&options.keypair)
        .map_err(|_| WalletPrepareError::Blocked("cannot read the configured keypair"))?;
    if keypair.pubkey() != payer {
        return Err(SetupRunError::PayerMismatch.into());
    }
    drop(keypair);
    let updated = write_public_config(&original, payer, &table_addresses)?;
    let prepared_tables: Vec<_> = tables.iter().map(|table| table.table).collect();
    let draft = serde_json::to_vec(&prepared_tables)
        .map_err(|_| WalletPrepareError::Blocked("cannot serialize ALT draft"))?;
    atomic_write(&draft_path, &draft)?;
    let mut runner = RpcSetupRunner::new(
        &rpc,
        payer,
        SetupMode {
            dry_run: false,
            allow_live_maintenance: true,
        },
        Some(options.keypair),
        SetupBudget::new(
            settings.native_reserve_lamports,
            authorized_debit,
            fees.iter().copied().max().unwrap_or(0),
        ),
    )
    .with_receipt(pending);
    let mut min_slot = market_slot;
    for create in tables.iter().filter_map(|table| table.create.as_ref()) {
        min_slot = run_step(&mut runner, create).await?;
    }
    for plan in scheduled_atas {
        let mint = report
            .atas
            .iter()
            .find(|ata| ata.address == plan.address())
            .ok_or(WalletPrepareError::Blocked(
                "ATA plan does not match the catalog",
            ))?
            .mint;
        let mut keys = vec![payer, plan.address()];
        if mint != WSOL_MINT {
            keys.push(mint);
        }
        let snapshot = refresh_snapshot(&rpc, &keys, min_slot).await?;
        if ata_status(&snapshot, payer, mint)?.balance.is_none() {
            min_slot = run_step(&mut runner, &plan_create_ata(&snapshot, payer, mint)?).await?;
        }
    }
    let wallet_snapshot = refresh_snapshot(&rpc, &[payer, wsol_ata], min_slot).await?;
    if let Some(plan) = plan_wrap_wsol(&wallet_snapshot, payer, options.wsol_target)? {
        if options.alt_only || wrap.is_none() {
            return Err(WalletPrepareError::Blocked("WSOL changed after preflight"));
        }
        min_slot = run_step(&mut runner, &plan).await?;
    }
    for table in &tables {
        let address = table.table.address;
        loop {
            let snapshot = refresh_snapshot(&rpc, &[payer, address], min_slot).await?;
            let Some(plan) = plan_extend_alt(&snapshot, payer, address, &table.extension)? else {
                break;
            };
            min_slot = run_step(&mut runner, &plan).await?;
        }
    }
    let active_slot =
        await_tables_activation(&rpc, payer, &table_addresses, min_slot, &covered_keys).await?;
    let (final_atas, missing) = plan_atas(&rpc, payer, &mints, active_slot).await?;
    let wallet_snapshot = refresh_snapshot(&rpc, &[payer, wsol_ata], active_slot).await?;
    let final_wallet = payer_status(&wallet_snapshot, payer)?;
    if !missing.is_empty()
        || final_wallet.wsol.balance.unwrap_or(0) < options.wsol_target
        || final_wallet.native_lamports < settings.native_reserve_lamports
    {
        return Err(WalletPrepareError::Blocked(
            "finalized wallet no longer meets the planned requirements",
        ));
    }
    if fs::read_to_string(&config)? != original {
        return Err(WalletPrepareError::Blocked(
            "live config changed during wallet preparation",
        ));
    }
    atomic_write(&config, updated.as_bytes())?;
    println!(
        "{}",
        json!({
            "status": "WALLET_PREPARED", "payer": payer.to_string(), "alt": first.table.address.to_string(),
            "lookup_tables": table_addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "alt_candidates": ranked.len(), "alt_covered": covered,
            "alt_active_at_finalized_slot": active_slot, "verified_atas": final_atas.len(),
            "native_lamports": final_wallet.native_lamports, "wsol_lamports": final_wallet.wsol.balance,
            "committed_setup_lamports": runner.committed_lamports(),
        })
    );
    Ok(())
}


