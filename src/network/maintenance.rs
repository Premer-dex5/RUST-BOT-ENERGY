//! Background account preparation. Reading, planning, and submitting are separate operations.
//! Canonical ATA layout and CreateIdempotent roles:
//! https://github.com/solana-program/associated-token-account/blob/main/interface/src/instruction.rs
//! Lookup table persistence and slot rules:
//! https://docs.rs/solana-address-lookup-table-interface/4.0.0/solana_address_lookup_table_interface/state/index.html

use std::collections::HashSet;
use std::future::Future;

use solana_address_lookup_table_interface::{
    instruction::{create_lookup_table, derive_lookup_table_address, extend_lookup_table},
    state::{AddressLookupTable, LOOKUP_TABLE_MAX_ADDRESSES, LOOKUP_TABLE_META_SIZE},
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::pubkey;
use spl_token_2022_interface::{
    extension::{
        ExtensionType, StateWithExtensions, account_len::try_calculate_account_len_from_mint_data,
    },
    state::{Account as TokenAccount, AccountState},
};
use thiserror::Error;

use crate::dex::{QuoteError, check_mint};
use crate::state::{Account, Bank, Pubkey};

pub const CLASSIC_TOKEN: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub const WSOL_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
pub const ASSOCIATED_TOKEN: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
pub const LOOKUP_TABLE_PROGRAM: Pubkey = pubkey!("AddressLookupTab1e1111111111111111111111111");
pub const SLOT_HASHES: Pubkey = pubkey!("SysvarS1otHashes111111111111111111111111111");
pub const MAX_EXTEND_ADDRESSES: usize = 20;

const SYSTEM: Pubkey = pubkey!("11111111111111111111111111111111");
const SYSVAR: Pubkey = pubkey!("Sysvar1111111111111111111111111111111111111");
const CLASSIC_ACCOUNT_LEN: usize = 165;
const SLOT_HASHES_LEN: usize = 512;
const SLOT_HASH_PAIR_LEN: usize = 40;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SetupError {
    #[error("RPC response has invalid count or duplicate addresses")]
    InvalidSnapshot,
    #[error("account {0} was not observed by RPC")]
    UnknownAccount(Pubkey),
    #[error("account {0} is absent")]
    MissingAccount(Pubkey),
    #[error("account {0} has invalid ownership or state")]
    InvalidAccount(Pubkey),
    #[error("unsupported token program {0}")]
    UnsupportedTokenProgram(Pubkey),
    #[error("mint policy rejected the requested account: {0}")]
    Mint(#[from] QuoteError),
    #[error("requested setup account {0} already exists")]
    AlreadyExists(Pubkey),
    #[error("lookup table is deactivating or frozen")]
    InactiveLookupTable,
    #[error("lookup table would exceed capacity")]
    LookupCapacity,
    #[error("lookup table's create slot was not verified in SlotHashes")]
    InvalidCreateSlot,
    #[error("invalid or missing RPC rent and fee quote")]
    MissingExpenseQuote,
    #[error("plan and account snapshot differ")]
    PlanSnapshotMismatch,
    #[error("native SOL would fall below the configured reserve")]
    ReserveInsufficient,
    #[error("maintenance costs exceed the configured budget")]
    ExpenseLimit,
    #[error("live maintenance is disabled")]
    LiveDisabled,
    #[error("previous maintenance submission is unresolved")]
    PreviousSubmissionPending,
    #[error("maintenance transport did not establish submission status: {0}")]
    Transport(String),
    #[error("arithmetic overflow")]
    Arithmetic,
}

/// A single background getMultipleAccounts response. Unrequested accounts and
/// requested accounts represented by an explicit RPC null remain distinct.
#[derive(Debug)]
pub struct SetupSnapshot {
    bank: Bank,
    absent: HashSet<Pubkey>,
}

impl SetupSnapshot {
    pub fn from_rpc(
        slot: u64,
        requested: &[Pubkey],
        rows: Vec<Option<Account>>,
    ) -> Result<Self, SetupError> {
        if requested.len() != rows.len() {
            return Err(SetupError::InvalidSnapshot);
        }
        let mut observed = HashSet::with_capacity(rows.len());
        let mut present = Vec::with_capacity(rows.len());
        let mut absent = HashSet::new();
        for (&key, row) in requested.iter().zip(rows) {
            if !observed.insert(key) {
                return Err(SetupError::InvalidSnapshot);
            }
            if let Some(account) = row {
                present.push((key, account));
            } else {
                absent.insert(key);
            }
        }
        Ok(Self {
            bank: Bank::new(slot, present),
            absent,
        })
    }

    pub fn slot(&self) -> u64 {
        self.bank.slot()
    }

    pub(super) fn observed(&self, address: &Pubkey) -> Result<Option<&Account>, SetupError> {
        if let Some(account) = self.bank.get(address) {
            return Ok(Some(account));
        }
        if self.absent.contains(address) {
            return Ok(None);
        }
        Err(SetupError::UnknownAccount(*address))
    }
}

/// `balance == None` means the canonical account was explicitly absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtaStatus {
    pub address: Pubkey,
    pub mint: Pubkey,
    pub token_program: Pubkey,
    pub balance: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayerStatus {
    pub address: Pubkey,
    pub slot: u64,
    pub native_lamports: u64,
    pub wsol: AtaStatus,
}

pub fn canonical_ata(
    owner: Pubkey,
    mint: Pubkey,
    token_program: Pubkey,
) -> Result<Pubkey, SetupError> {
    if !matches!(token_program, CLASSIC_TOKEN | TOKEN_2022) {
        return Err(SetupError::UnsupportedTokenProgram(token_program));
    }
    Pubkey::try_find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN,
    )
    .map(|(address, _)| address)
    .ok_or(SetupError::InvalidAccount(mint))
}

fn native_balance(snapshot: &SetupSnapshot, payer: Pubkey) -> Result<u64, SetupError> {
    let Some(account) = snapshot.observed(&payer)? else {
        return Ok(0);
    };
    if account.owner != SYSTEM || account.executable || !account.data.is_empty() {
        return Err(SetupError::InvalidAccount(payer));
    }
    Ok(account.lamports)
}

fn read_ata(
    snapshot: &SetupSnapshot,
    owner: Pubkey,
    mint: Pubkey,
    token_program: Pubkey,
) -> Result<AtaStatus, SetupError> {
    let address = canonical_ata(owner, mint, token_program)?;
    let balance = if let Some(account) = snapshot.observed(&address)? {
        if account.owner != token_program
            || account.executable
            || (token_program == CLASSIC_TOKEN && account.data.len() != CLASSIC_ACCOUNT_LEN)
        {
            return Err(SetupError::InvalidAccount(address));
        }
        let token = StateWithExtensions::<TokenAccount>::unpack(&account.data)
            .map_err(|_| SetupError::InvalidAccount(address))?;
        if token.base.owner.as_ref() != owner.as_ref()
            || token.base.mint.as_ref() != mint.as_ref()
            || token.base.state != AccountState::Initialized
        {
            return Err(SetupError::InvalidAccount(address));
        }
        let native_reserve = Option::<u64>::from(token.base.is_native);
        if mint == WSOL_MINT {
            let reserve = native_reserve.ok_or(SetupError::InvalidAccount(address))?;
            if token_program != CLASSIC_TOKEN
                || reserve
                    .checked_add(token.base.amount)
                    .is_none_or(|total| total > account.lamports)
            {
                return Err(SetupError::InvalidAccount(address));
            }
        } else if native_reserve.is_some() {
            return Err(SetupError::InvalidAccount(address));
        }
        Some(token.base.amount)
    } else {
        None
    };
    Ok(AtaStatus {
        address,
        mint,
        token_program,
        balance,
    })
}

pub fn payer_status(snapshot: &SetupSnapshot, payer: Pubkey) -> Result<PayerStatus, SetupError> {
    Ok(PayerStatus {
        address: payer,
        slot: snapshot.slot(),
        native_lamports: native_balance(snapshot, payer)?,
        wsol: read_ata(snapshot, payer, WSOL_MINT, CLASSIC_TOKEN)?,
    })
}

/// Target balance makes a later rerun safe. Existing unsynced native deposits
/// count toward backing before another transfer is considered.
pub(crate) fn wsol_shortfall(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    target: u64,
) -> Result<Option<u64>, SetupError> {
    let status = read_ata(snapshot, payer, WSOL_MINT, CLASSIC_TOKEN)?;
    let Some(balance) = status.balance else {
        return Ok(Some(target));
    };
    if balance >= target {
        return Ok(None);
    }
    let account = snapshot
        .observed(&status.address)?
        .ok_or(SetupError::MissingAccount(status.address))?;
    let token = StateWithExtensions::<TokenAccount>::unpack(&account.data)
        .map_err(|_| SetupError::InvalidAccount(status.address))?;
    let reserve = Option::<u64>::from(token.base.is_native)
        .ok_or(SetupError::InvalidAccount(status.address))?;
    let backing = account
        .lamports
        .checked_sub(reserve)
        .ok_or(SetupError::InvalidAccount(status.address))?;
    Ok(Some(target.saturating_sub(backing)))
}

pub fn ata_status(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    mint: Pubkey,
) -> Result<AtaStatus, SetupError> {
    if mint == WSOL_MINT {
        return read_ata(snapshot, payer, mint, CLASSIC_TOKEN);
    }
    let token_program = check_mint(&snapshot.bank, &mint)?.program;
    read_ata(snapshot, payer, mint, token_program)
}

fn ata_space(snapshot: &SetupSnapshot, status: AtaStatus) -> Result<usize, SetupError> {
    if status.token_program == CLASSIC_TOKEN {
        return Ok(CLASSIC_ACCOUNT_LEN);
    }
    let mint = snapshot
        .observed(&status.mint)?
        .ok_or(SetupError::MissingAccount(status.mint))?;
    try_calculate_account_len_from_mint_data(&mint.data, &[ExtensionType::ImmutableOwner])
        .map_err(|_| SetupError::InvalidAccount(status.mint))
}

#[derive(Debug, PartialEq, Eq)]
pub struct LookupTable {
    pub address: Pubkey,
    pub authority: Pubkey,
    pub last_extended_slot: u64,
    pub observed_slot: u64,
    addresses: Vec<Pubkey>,
    eligible_count: usize,
    lamports: u64,
}

impl LookupTable {
    pub fn allocated_addresses(&self) -> &[Pubkey] {
        &self.addresses
    }

    pub fn active_addresses(&self) -> &[Pubkey] {
        &self.addresses[..self.eligible_count]
    }

    pub(crate) fn lamports(&self) -> u64 {
        self.lamports
    }
}

/// Only a non-frozen table with the expected authority may be used or extended.
pub fn lookup_table_status(
    snapshot: &SetupSnapshot,
    address: Pubkey,
    payer: Pubkey,
) -> Result<Option<LookupTable>, SetupError> {
    let Some(account) = snapshot.observed(&address)? else {
        return Ok(None);
    };
    if account.owner != LOOKUP_TABLE_PROGRAM || account.executable {
        return Err(SetupError::InvalidAccount(address));
    }
    let table = AddressLookupTable::deserialize(&account.data)
        .map_err(|_| SetupError::InvalidAccount(address))?;
    let Some(authority) = table.meta.authority else {
        return Err(SetupError::InactiveLookupTable);
    };
    if table.meta.deactivation_slot != u64::MAX {
        return Err(SetupError::InactiveLookupTable);
    }
    let already_visible = usize::from(table.meta.last_extended_slot_start_index);
    if authority != payer
        || table.meta.last_extended_slot > snapshot.slot()
        || table.addresses.len() > LOOKUP_TABLE_MAX_ADDRESSES
        || already_visible > table.addresses.len()
    {
        return Err(SetupError::InvalidAccount(address));
    }
    let eligible_count = if snapshot.slot() > table.meta.last_extended_slot {
        table.addresses.len()
    } else {
        already_visible
    };
    Ok(Some(LookupTable {
        address,
        authority,
        last_extended_slot: table.meta.last_extended_slot,
        observed_slot: snapshot.slot(),
        addresses: table.addresses.into_owned(),
        eligible_count,
        lamports: account.lamports,
    }))
}

pub fn lookup_table_address(payer: Pubkey, recent_slot: u64) -> Pubkey {
    derive_lookup_table_address(&payer, recent_slot).0
}

fn slot_hash_entries(snapshot: &SetupSnapshot) -> Result<&[u8], SetupError> {
    let account = snapshot
        .observed(&SLOT_HASHES)?
        .ok_or(SetupError::MissingAccount(SLOT_HASHES))?;
    if account.owner != SYSVAR || account.executable {
        return Err(SetupError::InvalidCreateSlot);
    }
    let data = &account.data;
    let number: [u8; 8] = data
        .get(..8)
        .and_then(|n| n.try_into().ok())
        .ok_or(SetupError::InvalidCreateSlot)?;
    let number =
        usize::try_from(u64::from_le_bytes(number)).map_err(|_| SetupError::InvalidCreateSlot)?;
    if number > SLOT_HASHES_LEN {
        return Err(SetupError::InvalidCreateSlot);
    }
    data.get(8..8 + number * SLOT_HASH_PAIR_LEN)
        .ok_or(SetupError::InvalidCreateSlot)
}

pub fn latest_lookup_slot(snapshot: &SetupSnapshot) -> Result<u64, SetupError> {
    recent_lookup_slots(snapshot)?
        .next()
        .ok_or(SetupError::InvalidCreateSlot)
}

pub(crate) fn recent_lookup_slots(
    snapshot: &SetupSnapshot,
) -> Result<impl Iterator<Item = u64>, SetupError> {
    let mut slots: Vec<_> = slot_hash_entries(snapshot)?
        .chunks_exact(SLOT_HASH_PAIR_LEN)
        .filter_map(|entry| entry[..8].try_into().ok().map(u64::from_le_bytes))
        .filter(|slot| *slot <= snapshot.slot())
        .collect();
    slots.sort_unstable_by(|a, b| b.cmp(a));
    slots.dedup();
    Ok(slots.into_iter())
}

fn verify_recent_slot(snapshot: &SetupSnapshot, recent_slot: u64) -> Result<(), SetupError> {
    let present = recent_slot <= snapshot.slot()
        && slot_hash_entries(snapshot)?
            .chunks_exact(SLOT_HASH_PAIR_LEN)
            .any(|entry| entry[..8] == recent_slot.to_le_bytes());
    if !present {
        return Err(SetupError::InvalidCreateSlot);
    }
    Ok(())
}

#[derive(Debug)]
enum SetupIntent {
    Ata { mint: Pubkey },
    Wrap { target_lamports: u64 },
    TableCreate { recent_slot: u64 },
    TableExtend { addresses: Vec<Pubkey> },
}

/// A canonical maintenance operation. Its instructions cannot be supplied by callers.
#[derive(Debug)]
pub struct SetupPlan {
    payer: Pubkey,
    address: Pubkey,
    snapshot_slot: u64,
    required_rent_space: usize,
    existing_lamports: u64,
    wrapped_lamports: u64,
    intent: SetupIntent,
    instructions: Vec<Instruction>,
}

impl SetupPlan {
    pub fn payer(&self) -> Pubkey {
        self.payer
    }
    pub fn address(&self) -> Pubkey {
        self.address
    }
    pub fn required_rent_space(&self) -> usize {
        self.required_rent_space
    }
    pub fn instruction(&self) -> &Instruction {
        &self.instructions[0]
    }
    pub(crate) fn instructions(&self) -> &[Instruction] {
        &self.instructions
    }

    pub(crate) fn snapshot_slot(&self) -> u64 {
        self.snapshot_slot
    }

    pub(crate) fn required_accounts(&self) -> Vec<Pubkey> {
        let mut keys = vec![self.payer, self.address];
        match &self.intent {
            SetupIntent::Ata { mint } if *mint != WSOL_MINT => keys.push(*mint),
            SetupIntent::TableCreate { .. } => keys.push(SLOT_HASHES),
            _ => {}
        }
        keys
    }

    pub(crate) fn refreshed(&self, snapshot: &SetupSnapshot) -> Result<Self, SetupError> {
        let planned = match &self.intent {
            SetupIntent::Ata { mint } => plan_create_ata(snapshot, self.payer, *mint)?,
            SetupIntent::Wrap { target_lamports } => {
                plan_wrap_wsol(snapshot, self.payer, *target_lamports)?
                    .ok_or(SetupError::PlanSnapshotMismatch)?
            }
            SetupIntent::TableCreate { recent_slot } => {
                plan_create_alt(snapshot, self.payer, *recent_slot)?
            }
            SetupIntent::TableExtend { addresses } => {
                plan_extend_alt(snapshot, self.payer, self.address, addresses)?
                    .ok_or(SetupError::PlanSnapshotMismatch)?
            }
        };
        if planned.instructions != self.instructions {
            return Err(SetupError::PlanSnapshotMismatch);
        }
        Ok(planned)
    }
}

pub fn plan_create_ata(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    mint: Pubkey,
) -> Result<SetupPlan, SetupError> {
    native_balance(snapshot, payer)?;
    let ata = ata_status(snapshot, payer, mint)?;
    if ata.balance.is_some() {
        return Err(SetupError::AlreadyExists(ata.address));
    }
    let instruction = Instruction {
        program_id: ASSOCIATED_TOKEN,
        accounts: vec![
            AccountMeta::new(payer, true),
            AccountMeta::new(ata.address, false),
            AccountMeta::new_readonly(payer, false),
            AccountMeta::new_readonly(mint, false),
            AccountMeta::new_readonly(SYSTEM, false),
            AccountMeta::new_readonly(ata.token_program, false),
        ],
        data: vec![1],
    };
    Ok(SetupPlan {
        payer,
        address: ata.address,
        snapshot_slot: snapshot.slot(),
        required_rent_space: ata_space(snapshot, ata)?,
        existing_lamports: 0,
        wrapped_lamports: 0,
        intent: SetupIntent::Ata { mint },
        instructions: vec![instruction],
    })
}

pub(crate) fn wrap_wsol_instructions(
    payer: Pubkey,
    transfer_lamports: u64,
) -> Result<Vec<Instruction>, SetupError> {
    let ata = canonical_ata(payer, WSOL_MINT, CLASSIC_TOKEN)?;
    let mut instructions = Vec::with_capacity(2);
    if transfer_lamports > 0 {
        instructions.push(solana_system_interface::instruction::transfer(
            &payer,
            &ata,
            transfer_lamports,
        ));
    }
    // SPL Token SyncNative has tag 17 and a single writable account.
    instructions.push(Instruction {
        program_id: CLASSIC_TOKEN,
        accounts: vec![AccountMeta::new(ata, false)],
        data: vec![17],
    });
    Ok(instructions)
}

pub(crate) fn plan_wrap_wsol(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    target_lamports: u64,
) -> Result<Option<SetupPlan>, SetupError> {
    native_balance(snapshot, payer)?;
    let address = canonical_ata(payer, WSOL_MINT, CLASSIC_TOKEN)?;
    let account = snapshot
        .observed(&address)?
        .ok_or(SetupError::MissingAccount(address))?;
    let Some(wrapped_lamports) = wsol_shortfall(snapshot, payer, target_lamports)? else {
        return Ok(None);
    };
    Ok(Some(SetupPlan {
        payer,
        address,
        snapshot_slot: snapshot.slot(),
        required_rent_space: CLASSIC_ACCOUNT_LEN,
        existing_lamports: account.lamports,
        wrapped_lamports,
        intent: SetupIntent::Wrap { target_lamports },
        instructions: wrap_wsol_instructions(payer, wrapped_lamports)?,
    }))
}

pub fn plan_create_alt(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    recent_slot: u64,
) -> Result<SetupPlan, SetupError> {
    native_balance(snapshot, payer)?;
    verify_recent_slot(snapshot, recent_slot)?;
    let (instruction, address) = create_lookup_table(payer, payer, recent_slot);
    if snapshot.observed(&address)?.is_some() {
        return Err(SetupError::AlreadyExists(address));
    }
    Ok(SetupPlan {
        payer,
        address,
        snapshot_slot: snapshot.slot(),
        required_rent_space: LOOKUP_TABLE_META_SIZE,
        existing_lamports: 0,
        wrapped_lamports: 0,
        intent: SetupIntent::TableCreate { recent_slot },
        instructions: vec![instruction],
    })
}

/// Plans the first batch only. Observe its result before planning the next batch.
pub fn plan_extend_alt(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    table: Pubkey,
    desired: &[Pubkey],
) -> Result<Option<SetupPlan>, SetupError> {
    native_balance(snapshot, payer)?;
    let current =
        lookup_table_status(snapshot, table, payer)?.ok_or(SetupError::MissingAccount(table))?;
    let mut seen: HashSet<Pubkey> = current.addresses.iter().copied().collect();
    let mut new: Vec<_> = desired
        .iter()
        .copied()
        .filter(|address| seen.insert(*address))
        .collect();
    if new.is_empty() {
        return Ok(None);
    }
    if current.addresses.len() + new.len() > LOOKUP_TABLE_MAX_ADDRESSES {
        return Err(SetupError::LookupCapacity);
    }
    new.truncate(MAX_EXTEND_ADDRESSES);
    let new_space = LOOKUP_TABLE_META_SIZE + 32 * (current.addresses.len() + new.len());
    let instruction = extend_lookup_table(table, payer, Some(payer), new.clone());
    Ok(Some(SetupPlan {
        payer,
        address: table,
        snapshot_slot: snapshot.slot(),
        required_rent_space: new_space,
        existing_lamports: current.lamports,
        wrapped_lamports: 0,
        intent: SetupIntent::TableExtend { addresses: new },
        instructions: vec![instruction],
    }))
}

/// Chooses one canonical operation from a finalized wallet and market-account observation.
/// Record the address of a created lookup table before requesting its next batch.
pub fn next_required_setup(
    snapshot: &SetupSnapshot,
    payer: Pubkey,
    required_mints: &[Pubkey],
    lookup_table: Option<Pubkey>,
    desired_addresses: &[Pubkey],
) -> Result<Option<SetupPlan>, SetupError> {
    if let Some(table) = lookup_table {
        lookup_table_status(snapshot, table, payer)?.ok_or(SetupError::MissingAccount(table))?;
    }
    for &mint in required_mints {
        if ata_status(snapshot, payer, mint)?.balance.is_none() {
            return plan_create_ata(snapshot, payer, mint).map(Some);
        }
    }
    if desired_addresses.is_empty() {
        return Ok(None);
    }
    if let Some(table) = lookup_table {
        return plan_extend_alt(snapshot, payer, table, desired_addresses);
    }
    let recent_slot = latest_lookup_slot(snapshot)?;
    let table = lookup_table_address(payer, recent_slot);
    if lookup_table_status(snapshot, table, payer)?.is_some() {
        plan_extend_alt(snapshot, payer, table, desired_addresses)
    } else {
        plan_create_alt(snapshot, payer, recent_slot).map(Some)
    }
}

/// Runtime obtains rent for `rent_space` and an RPC fee quote for the exact prepared message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpenseQuote {
    pub rent_space: usize,
    pub minimum_rent_lamports: u64,
    pub network_fee_lamports: Option<u64>,
    pub fee_context_slot: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupCost {
    pub rent_top_up_lamports: u64,
    pub network_fee_lamports: u64,
    pub max_debit_lamports: u64,
}

/// Both non-dry-run operation and explicit maintenance enablement must be selected by the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupMode {
    pub dry_run: bool,
    pub allow_live_maintenance: bool,
}

impl Default for SetupMode {
    fn default() -> Self {
        Self {
            dry_run: true,
            allow_live_maintenance: false,
        }
    }
}

/// A budget-gated, single-use permit. Only `SetupBudget::execute` can construct it.
pub struct SetupAdmission<'a> {
    plan: &'a SetupPlan,
    cost: SetupCost,
}

impl SetupAdmission<'_> {
    pub fn plan(&self) -> &SetupPlan {
        self.plan
    }
    pub fn cost(&self) -> SetupCost {
        self.cost
    }
}

pub trait SetupTransport {
    /// Submit only the checked instruction using the approved fee and payer. A
    /// submission receipt does not establish that the account was created.
    fn submit<'a>(
        &'a mut self,
        admission: SetupAdmission<'a>,
    ) -> impl Future<Output = Result<[u8; 64], SetupError>> + Send + 'a;
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetupOutcome {
    Preview {
        address: Pubkey,
        cost: SetupCost,
    },
    Submitted {
        address: Pubkey,
        cost: SetupCost,
        signature: [u8; 64],
    },
}

#[derive(Debug)]
enum Pending {
    Uncertain,
    Submitted(Box<SetupPlan>),
}

/// Limits total quoted maintenance debits over the runtime instance. Reservations
/// are charged before the transport call and stay charged on uncertain outcomes.
#[derive(Debug)]
pub struct SetupBudget {
    reserve_lamports: u64,
    total_cap_lamports: u64,
    fee_cap_lamports: u64,
    committed_lamports: u64,
    pending: Option<Pending>,
}

impl SetupBudget {
    pub fn new(reserve_lamports: u64, total_cap_lamports: u64, fee_cap_lamports: u64) -> Self {
        Self {
            reserve_lamports,
            total_cap_lamports,
            fee_cap_lamports,
            committed_lamports: 0,
            pending: None,
        }
    }

    pub fn committed_lamports(&self) -> u64 {
        self.committed_lamports
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn check(
        &self,
        snapshot: &SetupSnapshot,
        plan: &SetupPlan,
        quote: ExpenseQuote,
    ) -> Result<SetupCost, SetupError> {
        if snapshot.slot() != plan.snapshot_slot {
            return Err(SetupError::PlanSnapshotMismatch);
        }
        let refreshed = plan.refreshed(snapshot)?;
        if refreshed.existing_lamports != plan.existing_lamports
            || refreshed.required_rent_space != plan.required_rent_space
        {
            return Err(SetupError::PlanSnapshotMismatch);
        }
        let fee = quote
            .network_fee_lamports
            .filter(|fee| *fee > 0)
            .ok_or(SetupError::MissingExpenseQuote)?;
        if quote.fee_context_slot < plan.snapshot_slot
            || quote.rent_space != plan.required_rent_space
            || quote.minimum_rent_lamports == 0
        {
            return Err(SetupError::MissingExpenseQuote);
        }
        let top_up = quote
            .minimum_rent_lamports
            .saturating_sub(plan.existing_lamports);
        let debit = top_up
            .checked_add(plan.wrapped_lamports)
            .and_then(|amount| amount.checked_add(fee))
            .ok_or(SetupError::Arithmetic)?;
        if fee > self.fee_cap_lamports
            || debit
                > self
                    .total_cap_lamports
                    .saturating_sub(self.committed_lamports)
        {
            return Err(SetupError::ExpenseLimit);
        }
        if native_balance(snapshot, plan.payer)?
            .checked_sub(debit)
            .is_none_or(|remaining| remaining < self.reserve_lamports)
        {
            return Err(SetupError::ReserveInsufficient);
        }
        Ok(SetupCost {
            rent_top_up_lamports: top_up,
            network_fee_lamports: fee,
            max_debit_lamports: debit,
        })
    }

    pub async fn execute<T: SetupTransport>(
        &mut self,
        snapshot: &SetupSnapshot,
        plan: SetupPlan,
        quote: ExpenseQuote,
        mode: SetupMode,
        transport: &mut T,
    ) -> Result<SetupOutcome, SetupError> {
        if mode.dry_run {
            let cost = self.check(snapshot, &plan, quote)?;
            return Ok(SetupOutcome::Preview {
                address: plan.address,
                cost,
            });
        }
        if !mode.allow_live_maintenance {
            return Err(SetupError::LiveDisabled);
        }
        if self.pending.is_some() {
            return Err(SetupError::PreviousSubmissionPending);
        }
        let cost = self.check(snapshot, &plan, quote)?;
        self.committed_lamports += cost.max_debit_lamports;
        self.pending = Some(Pending::Uncertain);
        let signature = transport
            .submit(SetupAdmission { plan: &plan, cost })
            .await?;
        let address = plan.address;
        self.pending = Some(Pending::Submitted(Box::new(plan)));
        Ok(SetupOutcome::Submitted {
            address,
            cost,
            signature,
        })
    }

    /// Observe actual account state in a later finalized RPC snapshot before
    /// another explicit batch. A lost submit response remains locked.
    pub fn observe_finalized_setup(
        &mut self,
        snapshot: &SetupSnapshot,
    ) -> Result<bool, SetupError> {
        let Some(pending) = &self.pending else {
            return Ok(true);
        };
        let Pending::Submitted(plan) = pending else {
            return Ok(false);
        };
        if snapshot.slot() <= plan.snapshot_slot {
            return Ok(false);
        }
        let establishes_result = match &plan.intent {
            SetupIntent::Ata { mint } => ata_status(snapshot, plan.payer, *mint)?.balance.is_some(),
            SetupIntent::Wrap { target_lamports } => ata_status(snapshot, plan.payer, WSOL_MINT)?
                .balance
                .is_some_and(|balance| balance >= *target_lamports),
            SetupIntent::TableCreate { .. } => {
                lookup_table_status(snapshot, plan.address, plan.payer)?.is_some()
            }
            SetupIntent::TableExtend { addresses } => {
                lookup_table_status(snapshot, plan.address, plan.payer)?.is_some_and(|table| {
                    addresses
                        .iter()
                        .all(|key| table.allocated_addresses().contains(key))
                })
            }
        };
        if establishes_result {
            self.pending = None;
        }
        Ok(establishes_result)
    }
}
