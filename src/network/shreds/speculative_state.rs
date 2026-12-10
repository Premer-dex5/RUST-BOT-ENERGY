//! Isolated account projections for explicitly supported swap instructions.
//!
//! An entry recovered from shreds proves neither execution nor market order.
//! Trusted execution and row attribution are required to reconcile a projection.
//! This module writes neither to the canonical StateStore nor to the network.
//!
//! A relay estimate keeps the bank's original Clock and changes only market
//! rows. The CPMM and fixed-fee Orca variants need only the market closure in
//! this mode. The full projection also validates the actor's public accounts.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use solana_address_lookup_table_interface::state::AddressLookupTable;
use solana_message::{VersionedMessage, compiled_instruction::CompiledInstruction};
use solana_pubkey::pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use thiserror::Error;

use spl_token_2022_interface::instruction::MAX_SIGNERS;

use crate::{
    dex::{self, DexKind, QuoteError, raydium_cpmm::CPMM_PROGRAM_ID},
    network::maintenance::{
        ASSOCIATED_TOKEN, CLASSIC_TOKEN, LOOKUP_TABLE_PROGRAM, TOKEN_2022, WSOL_MINT, canonical_ata,
    },
    state::{Account, Bank, Clock, Pubkey},
};

mod amm_v4;
mod clmm;
mod dlmm;
mod jupiter;
mod jupiter_projection;
mod orca;
mod pump;

const COMPUTE_BUDGET: Pubkey = pubkey!("ComputeBudget111111111111111111111111111111");
const SYSTEM: Pubkey = pubkey!("11111111111111111111111111111111");
const RENT: Pubkey = pubkey!("SysvarRent111111111111111111111111111111111");
const RECENT_BLOCKHASHES: Pubkey = pubkey!("SysvarRecentB1ockHashes11111111111111111111");
const POOL: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const AMM_CONFIG: [u8; 8] = [218, 244, 33, 104, 203, 203, 43, 111];
const OBSERVATION: [u8; 8] = [122, 174, 197, 53, 129, 9, 165, 132];
const SWAP_BASE_INPUT: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
const FEE_DENOMINATOR: u128 = 1_000_000;
const MAX_PROJECTION_AGE_SLOTS: u64 = 3;

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SpeculationError {
    #[error("malformed or unsupported transaction message")]
    MalformedMessage,
    #[error("lookup table requires a trusted account: {0}")]
    MissingLookupTable(Pubkey),
    #[error("lookup table is inactive, malformed, or lacks the requested index: {0}")]
    InvalidLookupTable(Pubkey),
    #[error("exact transaction predecessor is not verified")]
    OrderingUnverified,
    #[error("relay projection bank slot or Clock is outside the allowed snapshot")]
    RelayBankSlot,
    #[error("relay projection bank contains a future account: {0}")]
    RelayFutureAccount(Pubkey),
    #[error("relay transaction is already attributed to writable account: {0}")]
    RelayAlreadyApplied(Pubkey),
    #[cfg(test)]
    #[error("relay transaction signatures do not verify")]
    RelayInvalidSignature,
    #[error("relay side instruction may write a protected market or projection account: {0}")]
    RelaySideInstructionMarketWrite(Pubkey),
    #[error("unsupported DEX state transition: {0:?}")]
    UnsupportedDex(DexKind),
    #[error("unsupported speculative transaction shape: {0}")]
    UnsupportedInstruction(&'static str),
    #[error("required speculative account absent: {0}")]
    MissingAccount(Pubkey),
    #[error("invalid speculative account: {0}")]
    InvalidAccount(Pubkey),
    #[error("projection calculation overflow or insufficient transfer balance")]
    Arithmetic,
    #[error("projected swap violates the decoded minimum output")]
    Slippage,
    #[error(transparent)]
    Quote(#[from] QuoteError),
}

#[derive(Debug)]
pub struct ResolvedWatchedTx<'a> {
    pub signature: Signature,
    pub watched_writable: Vec<Pubkey>,
    slot: u64,
    message: &'a VersionedMessage,
    #[cfg(test)]
    signatures: &'a [Signature],
    keys: Vec<Pubkey>,
}

impl ResolvedWatchedTx<'_> {
    pub(crate) fn account_keys(&self) -> &[Pubkey] {
        &self.keys
    }

    fn is_swap_actor(&self, index: usize, scope: ProjectionScope) -> bool {
        match scope {
            ProjectionScope::JupiterRelay { authority } => index == usize::from(authority),
            ProjectionScope::Relay => index == 0 && self.message.is_signer(index),
            ProjectionScope::ExactPredecessor => {
                index == 0
                    && self.message.is_signer(index)
                    && self.message.header().num_required_signatures == 1
            }
        }
    }
}

/// Verify that the locally signed fixture actually carries the asserted identity.


/// A watched match is a message dependency, including accounts passed to CPI.
/// It says nothing about whether the account will be modified on-chain.
pub fn filter_watched_transaction<'a>(
    tx: &'a VersionedTransaction,
    lookup_bank: &Bank,
    tx_slot: u64,
    watched: &BTreeSet<Pubkey>,
) -> Result<Option<ResolvedWatchedTx<'a>>, SpeculationError> {
    let message = &tx.message;
    if matches!(message, VersionedMessage::V1(_)) || tx.sanitize().is_err() {
        return Err(SpeculationError::MalformedMessage);
    }
    let signature = tx
        .signatures
        .first()
        .copied()
        .ok_or(SpeculationError::MalformedMessage)?;
    if signature == Signature::default() {
        return Err(SpeculationError::MalformedMessage);
    }
    let mut keys = message.static_account_keys().to_vec();
    if let Some(lookups) = message.address_table_lookups() {
        let mut writable = Vec::new();
        let mut readonly = Vec::new();
        let mut seen = BTreeSet::new();
        for lookup in lookups {
            let key = lookup.account_key;
            let invalid = SpeculationError::InvalidLookupTable(key);
            let row = lookup_bank
                .get(&key)
                .ok_or(SpeculationError::MissingLookupTable(key))?;
            if row.owner != LOOKUP_TABLE_PROGRAM || row.executable || !seen.insert(key) {
                return Err(invalid);
            }
            let table = AddressLookupTable::deserialize(&row.data).map_err(|_| invalid.clone())?;
            let count = table.addresses.len();
            let last = table.meta.last_extended_slot;
            let prefix = usize::from(table.meta.last_extended_slot_start_index);
            if table.meta.deactivation_slot != u64::MAX
                || last > lookup_bank.slot().min(tx_slot)
                || count > 256
                || prefix > count
            {
                return Err(invalid);
            }
            let active = if last == tx_slot { prefix } else { count };
            for (indexes, output) in [
                (&lookup.writable_indexes, &mut writable),
                (&lookup.readonly_indexes, &mut readonly),
            ] {
                for &index in indexes {
                    let index = usize::from(index);
                    if index >= active {
                        return Err(invalid);
                    }
                    output.push(table.addresses[index]);
                }
            }
        }
        keys.extend(writable);
        keys.extend(readonly);
    }
    if keys.iter().copied().collect::<BTreeSet<_>>().len() != keys.len() {
        return Err(SpeculationError::MalformedMessage);
    }
    let watched_writable: Vec<_> = keys
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(index, key)| {
            (watched.contains(&key) && writable(message, index)).then_some(key)
        })
        .collect();
    Ok((!watched_writable.is_empty()).then_some(ResolvedWatchedTx {
        signature,
        watched_writable,
        slot: tx_slot,
        message,
        #[cfg(test)]
        signatures: &tx.signatures,
        keys,
    }))
}

fn writable(message: &VersionedMessage, index: usize) -> bool {
    message.is_maybe_writable_with_reserved_addresses(index, None::<&BTreeSet<Pubkey>>)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxPosition {
    pub slot: u64,
    pub index: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderEvidence {
    Unverified,
    /// Trusted caller attests that the supplied bank includes all and only
    /// state changes before this transaction index in a coherent chain.
    /// Shred receipt, entry order and account slot numbers alone are insufficient.
    ExactPredecessor {
        slot: u64,
        next_index: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconciliation {
    Unrelated,
    AwaitingObservedRows,
    Superseded,
    Reverted,
    Matched,
    Mismatch { account: Pubkey },
}

#[derive(Debug)]
pub struct SpeculativeQuote {
    pub position: TxPosition,
    pub signature: Signature,
    pub pool: Pubkey,
    pub amount_in: u64,
    pub predicted_amount_out: u64,
    bank: Bank,
    expected_market_writes: BTreeMap<Pubkey, Account>,
}

impl SpeculativeQuote {
    pub fn predict(
        base: &Bank,
        tx: &ResolvedWatchedTx<'_>,
        position: TxPosition,
        order: OrderEvidence,
    ) -> Result<Self, SpeculationError> {
        let clock = base.clock().ok_or(SpeculationError::OrderingUnverified)?;
        if order
            != (OrderEvidence::ExactPredecessor {
                slot: position.slot,
                next_index: position.index,
            })
            || base.slot() != position.slot
            || clock.slot != position.slot
            || tx.slot != position.slot
        {
            return Err(SpeculationError::OrderingUnverified);
        }
        let swap = find_swap(tx, false)?;
        let SwapProgram::Dex(kind) = swap.program else {
            return Err(SpeculationError::OrderingUnverified);
        };
        let effect = project_direct(
            base,
            tx,
            kind,
            swap.instruction,
            clock,
            ProjectionScope::ExactPredecessor,
        )?;
        Ok(Self::from_effect(base, tx.signature, position, effect))
    }

    /// What-if quote on a recent, coherently observed bank. Shred metadata
    /// locates the assumed transition, but does not prove a bank predecessor,
    /// replay eligibility or successful execution on the recipient's fork.
    /// Signature verification is outside the projection model.
    pub(crate) fn predict_from_relay(
        base: &Bank,
        tx: &ResolvedWatchedTx<'_>,
        position: TxPosition,
        route_market_keys: &[Pubkey],
    ) -> Result<Self, SpeculationError> {
        let clock = base.clock().ok_or(SpeculationError::RelayBankSlot)?;
        if tx.slot != position.slot
            || clock.slot != base.slot()
            || position
                .slot
                .checked_sub(base.slot())
                .is_none_or(|age| age > MAX_PROJECTION_AGE_SLOTS)
        {
            return Err(SpeculationError::RelayBankSlot);
        }
        let swap = find_swap(tx, true)?;
        let jupiter = match swap.program {
            SwapProgram::Dex(_) => None,
            SwapProgram::Jupiter => {
                Some(jupiter_projection::direct_leg(base, tx, swap.instruction)?)
            }
        };
        let (kind, instruction, scope) = match &jupiter {
            Some(leg) => (
                leg.dex,
                &leg.instruction,
                ProjectionScope::JupiterRelay {
                    authority: leg.authority,
                },
            ),
            None => {
                let SwapProgram::Dex(kind) = swap.program else {
                    return Err(SpeculationError::MalformedMessage);
                };
                (kind, swap.instruction, ProjectionScope::Relay)
            }
        };
        let checks_actor_rows =
            jupiter.is_some() || !matches!(kind, DexKind::RaydiumCpmm | DexKind::OrcaWhirlpool);
        for side in &swap.side_writes {
            let address = tx.keys[usize::from(side.account)];
            if route_market_keys.contains(&address)
                || tx.watched_writable.contains(&address)
                || (checks_actor_rows
                    && side.opaque
                    && swap.instruction.accounts.contains(&side.account))
            {
                return Err(SpeculationError::RelaySideInstructionMarketWrite(address));
            }
        }
        for &account in &swap.instruction.accounts {
            let index = usize::from(account);
            let address = tx.keys[index];
            if writable(tx.message, index)
                && base.account_transaction(&address) == Some(tx.signature.as_array())
            {
                return Err(SpeculationError::RelayAlreadyApplied(address));
            }
        }
        let mut effect = project_direct(base, tx, kind, instruction, clock, scope)?;
        if let Some(leg) = &jupiter {
            if effect.amount_out < leg.minimum_out {
                return Err(SpeculationError::Slippage);
            }
            for &account in &swap.instruction.accounts[..leg.prefix_len] {
                let index = usize::from(account);
                let key = tx.keys[index];
                if writable(tx.message, index)
                    && (route_market_keys.contains(&key)
                        || tx.watched_writable.contains(&key)
                        || effect.market_keys.contains(&key))
                {
                    return Err(SpeculationError::RelaySideInstructionMarketWrite(key));
                }
            }
        }
        for key in &effect.market_keys {
            if swap
                .side_writes
                .iter()
                .any(|side| tx.keys[usize::from(side.account)] == *key)
            {
                return Err(SpeculationError::RelaySideInstructionMarketWrite(*key));
            }
            if base
                .account_observed_slot(key)
                .is_some_and(|observed| observed > base.slot())
            {
                return Err(SpeculationError::RelayFutureAccount(*key));
            }
        }
        effect
            .writes
            .retain(|address, _| effect.market_keys.contains(address));
        Ok(Self::from_effect(base, tx.signature, position, effect))
    }

    fn from_effect(
        base: &Bank,
        signature: Signature,
        position: TxPosition,
        effect: MarketEffect,
    ) -> Self {
        let expected_market_writes = effect
            .market_keys
            .iter()
            .filter_map(|key| {
                let expected = effect.writes.get(key)?;
                (base.get(key) != Some(expected)).then(|| (*key, expected.clone()))
            })
            .collect();
        let bank = Bank::new(
            base.slot(),
            base.entries().map(|(key, row)| {
                let sampled = effect.writes.get(key).unwrap_or(row);
                (*key, sampled.clone())
            }),
        );
        Self {
            position,
            signature,
            pool: effect.pool,
            amount_in: effect.amount_in,
            predicted_amount_out: effect.amount_out,
            bank,
            expected_market_writes,
        }
    }

    /// No row provenance is copied into this prediction. It is suitable for
    /// read-only route estimates and isolated unsigned builds.
    pub fn bank_for_dry_quote(&self) -> &Bank {
        &self.bank
    }

    #[cfg(test)]
    fn into_bank(self) -> Bank {
        self.bank
    }

    pub(crate) fn market_writes(&self) -> impl Iterator<Item = (Pubkey, &Account)> {
        self.expected_market_writes
            .iter()
            .map(|(key, row)| (*key, row))
    }

    pub fn expired_at(&self, slot: u64) -> bool {
        slot.saturating_sub(self.position.slot) >= MAX_PROJECTION_AGE_SLOTS
    }

    /// Match exact row provenance as well as payload. A later account write or
    /// an ACK cannot verify this transition.
    pub fn reconcile(
        &self,
        position: TxPosition,
        signature: Signature,
        execution_succeeded: Option<bool>,
        observed: &Bank,
    ) -> Reconciliation {
        if self.position != position || self.signature != signature {
            return Reconciliation::Unrelated;
        }
        match execution_succeeded {
            Some(false) => return Reconciliation::Reverted,
            None => return Reconciliation::AwaitingObservedRows,
            Some(true) => {}
        }
        if observed.slot() < position.slot {
            return Reconciliation::AwaitingObservedRows;
        }
        let mut waiting = false;
        for (key, expected) in &self.expected_market_writes {
            let slot = observed.account_observed_slot(key);
            if slot.is_some_and(|slot| slot > position.slot) {
                return Reconciliation::Superseded;
            }
            if slot != Some(position.slot)
                || observed.account_transaction(key).map(|id| id.as_slice())
                    != Some(signature.as_ref())
            {
                waiting = true;
                continue;
            }
            if observed.get(key) != Some(expected) {
                return Reconciliation::Mismatch { account: *key };
            }
        }
        if waiting {
            Reconciliation::AwaitingObservedRows
        } else {
            Reconciliation::Matched
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectionScope {
    ExactPredecessor,
    Relay,
    JupiterRelay { authority: u8 },
}

fn project_direct(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    kind: DexKind,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    match kind {
        DexKind::RaydiumCpmm => project_cpmm(base, tx, swap, clock, scope),
        DexKind::RaydiumClmm => clmm::project(base, tx, swap, clock, scope),
        DexKind::RaydiumAmmV4 => amm_v4::project(base, tx, swap, clock, scope),
        DexKind::OrcaWhirlpool => orca::project(base, tx, swap, clock, scope),
        DexKind::MeteoraDlmm => dlmm::project(base, tx, swap, clock, scope),
        DexKind::PumpSwap => pump::project(base, tx, swap, clock, scope),
    }
}

#[derive(Clone, Copy)]
enum SwapProgram {
    Dex(DexKind),
    Jupiter,
}

struct WatchedSwap<'a> {
    program: SwapProgram,
    instruction: &'a CompiledInstruction,
    side_writes: Vec<SideWrite>,
}

struct SideWrite {
    account: u8,
    opaque: bool,
}

fn find_swap<'a>(
    tx: &'a ResolvedWatchedTx<'_>,
    allow_side_instructions: bool,
) -> Result<WatchedSwap<'a>, SpeculationError> {
    let mut budget = BTreeSet::new();
    let mut swap = None;
    let mut side_writes = Vec::new();
    for instruction in tx.message.instructions() {
        let program = tx.keys[usize::from(instruction.program_id_index)];
        if program == COMPUTE_BUDGET {
            if allow_side_instructions {
                continue;
            }
            let tag = compute_budget_tag(instruction).ok_or(
                SpeculationError::UnsupportedInstruction("compute budget variant"),
            )?;
            if !budget.insert(tag) {
                return Err(SpeculationError::UnsupportedInstruction(
                    "duplicate compute budget instruction",
                ));
            }
        } else if let Some(program) = DexKind::from_program(program)
            .ok()
            .map(SwapProgram::Dex)
            .or_else(|| {
                (allow_side_instructions && program == jupiter::PROGRAM_ID)
                    .then_some(SwapProgram::Jupiter)
            })
        {
            if swap.replace((program, instruction)).is_some() {
                return Err(SpeculationError::UnsupportedInstruction(
                    "multiple swap instructions",
                ));
            }
        } else if allow_side_instructions {
            let known_writes = wallet_write_accounts(tx, program, instruction);
            // An opaque program may write any message-writable account passed
            // to it, including through CPI. The same account can be promoted
            // to writable by a different instruction in this message.
            let accounts = known_writes.unwrap_or(&instruction.accounts);
            side_writes.extend(
                accounts
                    .iter()
                    .copied()
                    .filter(|&account| writable(tx.message, usize::from(account)))
                    .map(|account| SideWrite {
                        account,
                        opaque: known_writes.is_none(),
                    }),
            );
        } else {
            return Err(SpeculationError::UnsupportedInstruction(
                "CPI or unknown top-level program",
            ));
        }
    }
    let (program, instruction) =
        swap.ok_or(SpeculationError::UnsupportedInstruction("no direct swap"))?;
    Ok(WatchedSwap {
        program,
        instruction,
        side_writes,
    })
}

/// Allow exact setup/cleanup ABI shapes and return only the roles each
/// instruction can write. An authority may also be writable elsewhere in the
/// message (for example the fee payer), without being written in this role.
fn wallet_write_accounts<'a>(
    tx: &ResolvedWatchedTx<'_>,
    program: Pubkey,
    instruction: &'a CompiledInstruction,
) -> Option<&'a [u8]> {
    let accounts = instruction.accounts.as_slice();
    let data = instruction.data.as_slice();
    let key = |index: u8| tx.keys[usize::from(index)];
    let signer = |index: u8| tx.message.is_signer(usize::from(index));
    let writes = match (program, data, accounts) {
        // SystemInstruction uses a bincode u32 tag.
        (SYSTEM, [0, 0, 0, 0, ..], [from, to])
            if data.len() == 52 && signer(*from) && signer(*to) =>
        {
            2
        }
        (SYSTEM, [2, 0, 0, 0, ..], [from, _]) if data.len() == 12 && signer(*from) => 2,
        // AdvanceNonceAccount writes the nonce. The signed authority can also
        // be the globally writable fee payer in the transaction.
        (SYSTEM, [4, 0, 0, 0], [_, hashes, authority])
            if key(*hashes) == RECENT_BLOCKHASHES && signer(*authority) =>
        {
            1
        }
        // TokenInstruction::SyncNative (17), optionally with the Rent sysvar.
        (CLASSIC_TOKEN | TOKEN_2022, [17], [_]) => 1,
        (CLASSIC_TOKEN | TOKEN_2022, [17], [_, rent]) if key(*rent) == RENT => 1,
        // TokenInstruction::CloseAccount (9), single authority or SPL multisig.
        (CLASSIC_TOKEN | TOKEN_2022, [9], [_, _, authority]) if signer(*authority) => 2,
        (CLASSIC_TOKEN | TOKEN_2022, [9], [_, _, _, first, others @ ..])
            if others.len() < MAX_SIGNERS
                && signer(*first)
                && others.iter().copied().all(signer) =>
        {
            2
        }
        (ASSOCIATED_TOKEN, [1], [funding, ata, owner, mint, system, token])
            if signer(*funding)
                && key(*system) == SYSTEM
                && canonical_ata(key(*owner), key(*mint), key(*token)) == Ok(key(*ata)) =>
        {
            2
        }
        _ => return None,
    };
    let writable_accounts = &accounts[..writes];
    writable_accounts
        .iter()
        .all(|&index| writable(tx.message, usize::from(index)))
        .then_some(writable_accounts)
}

fn compute_budget_tag(instruction: &CompiledInstruction) -> Option<u8> {
    if !instruction.accounts.is_empty() {
        return None;
    }
    match instruction.data.as_slice() {
        [1, a, b, c, d] => {
            let heap = u32::from_le_bytes([*a, *b, *c, *d]);
            ((32 * 1024..=256 * 1024).contains(&heap) && heap.is_multiple_of(1024)).then_some(1)
        }
        [tag @ 2, _, _, _, _] | [tag @ 3, _, _, _, _, _, _, _, _] => Some(*tag),
        [4, a, b, c, d] => (u32::from_le_bytes([*a, *b, *c, *d]) != 0).then_some(4),
        _ => None,
    }
}

struct MarketEffect {
    pool: Pubkey,
    amount_in: u64,
    amount_out: u64,
    market_keys: Vec<Pubkey>,
    writes: BTreeMap<Pubkey, Account>,
}

fn project_cpmm(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    if swap.data.len() != 24
        || !swap.data.starts_with(&SWAP_BASE_INPUT)
        || swap.accounts.len() != 13
    {
        return Err(SpeculationError::UnsupportedInstruction("CPMM swap ABI"));
    }
    let keys: [Pubkey; 13] = std::array::from_fn(|i| tx.keys[usize::from(swap.accounts[i])]);
    let [
        payer,
        authority,
        config,
        pool,
        user_in,
        user_out,
        vault_in,
        vault_out,
        token_in,
        token_out,
        mint_in,
        mint_out,
        observation,
    ] = keys;
    if !tx.watched_writable.contains(&pool)
        || !tx.is_swap_actor(usize::from(swap.accounts[0]), scope)
        || [3, 4, 5, 6, 7, 12]
            .into_iter()
            .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
        || [token_in, token_out] != [CLASSIC_TOKEN; 2]
        || keys.iter().copied().collect::<BTreeSet<_>>().len() != 12
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "CPMM account roles or token program",
        ));
    }
    if scope == ProjectionScope::ExactPredecessor
        && owned(base, payer, Pubkey::default(), 0, &[])?.lamports < 5_000
    {
        return Err(SpeculationError::InvalidAccount(payer));
    }

    let row = owned(base, pool, CPMM_PROGRAM_ID, 637, &POOL)?;
    let cfg = owned(base, config, CPMM_PROGRAM_ID, 236, &AMM_CONFIG)?;
    let oracle = owned(base, observation, CPMM_PROGRAM_ID, 4_075, &OBSERVATION)?;
    let pool_data = &row.data;
    if pool_data[390] != 0 {
        return Err(SpeculationError::UnsupportedInstruction(
            "CPMM creator fee state",
        ));
    }
    static AUTHORITY: OnceLock<(Pubkey, u8)> = OnceLock::new();
    let (canonical_authority, bump) = *AUTHORITY.get_or_init(|| {
        Pubkey::find_program_address(&[b"vault_and_lp_mint_auth_seed"], &CPMM_PROGRAM_ID)
    });
    let zero = read_key(pool_data, 168);
    let one = read_key(pool_data, 200);
    let side = match [mint_in, mint_out] {
        path if path == [zero, one] => 0,
        path if path == [one, zero] => 1,
        _ => return Err(SpeculationError::InvalidAccount(pool)),
    };
    if authority != canonical_authority
        || bump != pool_data[328]
        || read_key(pool_data, 8) != config
        || read_key(pool_data, 296) != observation
        || [read_key(pool_data, 232), read_key(pool_data, 264)] != [CLASSIC_TOKEN; 2]
        || [
            read_key(pool_data, 72 + 32 * side),
            read_key(pool_data, 72 + 32 * (1 - side)),
        ] != [vault_in, vault_out]
        || read_key(&oracle.data, 11) != pool
    {
        return Err(SpeculationError::InvalidAccount(pool));
    }
    let timestamp =
        u64::try_from(clock.unix_timestamp).map_err(|_| SpeculationError::OrderingUnverified)?;
    let amount_in = read_u64(&swap.data, 8);
    let minimum_out = read_u64(&swap.data, 16);
    let quote = dex::quote_exact_in(base, DexKind::RaydiumCpmm, pool, mint_in, amount_in)?;
    if quote.amount_out < minimum_out {
        return Err(SpeculationError::Slippage);
    }
    let [trade_fee] = quote.fees.as_slice() else {
        return Err(SpeculationError::InvalidAccount(pool));
    };
    if trade_fee.mint != mint_in {
        return Err(SpeculationError::InvalidAccount(pool));
    }

    let input_before =
        dex::token_vault_amount(base, &vault_in, &mint_in, &CLASSIC_TOKEN, Some(&authority))?;
    let output_before = dex::token_vault_amount(
        base,
        &vault_out,
        &mint_out,
        &CLASSIC_TOKEN,
        Some(&authority),
    )?;
    let reserves = if side == 0 {
        [input_before, output_before]
    } else {
        [output_before, input_before]
    };
    let mut net_reserves = [0; 2];
    for (i, reserve) in reserves.into_iter().enumerate() {
        net_reserves[i] = reserve
            .checked_sub(read_u64(pool_data, 341 + i * 8))
            .and_then(|v| v.checked_sub(read_u64(pool_data, 357 + i * 8)))
            .and_then(|v| v.checked_sub(read_u64(pool_data, 397 + i * 8)))
            .filter(|&v| v != 0)
            .ok_or(SpeculationError::Arithmetic)?;
    }
    let mut next_pool = pool_data.to_vec();
    let protocol_rate = read_u64(&cfg.data, 20);
    let fund_rate = read_u64(&cfg.data, 28);
    if u128::from(protocol_rate) + u128::from(fund_rate) > FEE_DENOMINATOR {
        return Err(SpeculationError::InvalidAccount(config));
    }
    for (offset, rate) in [(341 + side * 8, protocol_rate), (357 + side * 8, fund_rate)] {
        let fee = (u128::from(trade_fee.amount) * u128::from(rate) / FEE_DENOMINATOR) as u64;
        let value = read_u64(pool_data, offset)
            .checked_add(fee)
            .ok_or(SpeculationError::Arithmetic)?;
        next_pool[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    next_pool[381..389].copy_from_slice(&clock.epoch.to_le_bytes());
    let next_oracle = project_observation(oracle, timestamp, net_reserves, observation)?;
    let in_delta = i128::from(amount_in);
    let out_delta = i128::from(quote.amount_out);
    let mut writes = BTreeMap::from([
        (pool, with_data(row, next_pool, row.lamports)),
        (observation, next_oracle),
        (
            vault_in,
            project_token(base, vault_in, mint_in, authority, in_delta)?,
        ),
        (
            vault_out,
            project_token(base, vault_out, mint_out, authority, -out_delta)?,
        ),
    ]);
    if scope == ProjectionScope::ExactPredecessor {
        writes.insert(
            user_in,
            project_token(base, user_in, mint_in, payer, -in_delta)?,
        );
        writes.insert(
            user_out,
            project_token(base, user_out, mint_out, payer, out_delta)?,
        );
    }
    Ok(MarketEffect {
        pool,
        amount_in,
        amount_out: quote.amount_out,
        market_keys: vec![pool, observation, vault_in, vault_out],
        writes,
    })
}

fn project_observation(
    oracle: &Account,
    timestamp: u64,
    reserves: [u64; 2],
    observation: Pubkey,
) -> Result<Account, SpeculationError> {
    const LAST_UPDATE: usize = 4_043;
    let mut data = oracle.data.to_vec();
    let index = usize::from(u16::from_le_bytes(data[9..11].try_into().unwrap()));
    if index >= 100 || data[8] > 1 {
        return Err(SpeculationError::InvalidAccount(observation));
    }
    let start = 43 + index * 40;
    if data[8] == 0 {
        data[8] = 1;
        data[start..start + 8].copy_from_slice(&timestamp.to_le_bytes());
        data[start + 8..start + 40].fill(0);
    } else {
        let last_observation = read_u64(&data, start);
        let last_update = read_u64(&data, LAST_UPDATE);
        if last_update == 0 {
            data[LAST_UPDATE..LAST_UPDATE + 8].copy_from_slice(&last_observation.to_le_bytes());
        }
        let elapsed = timestamp.saturating_sub(read_u64(&data, LAST_UPDATE));
        let age = timestamp.saturating_sub(last_observation);
        if elapsed == 0 || age == 0 {
            return Ok(with_data(oracle, data, oracle.lamports));
        }
        let target = if age < 15 {
            start
        } else {
            let next = (index + 1) % 100;
            data[9..11].copy_from_slice(&(next as u16).to_le_bytes());
            let target = 43 + next * 40;
            data[target..target + 8].copy_from_slice(&timestamp.to_le_bytes());
            target
        };
        for (i, offset) in [8, 24].into_iter().enumerate() {
            let previous = u128::from_le_bytes(
                data[start + offset..start + offset + 16]
                    .try_into()
                    .unwrap(),
            );
            let price = (u128::from(reserves[1 - i]) << 32) / u128::from(reserves[i]);
            let increase = price
                .checked_mul(u128::from(elapsed))
                .ok_or(SpeculationError::Arithmetic)?;
            data[target + offset..target + offset + 16]
                .copy_from_slice(&previous.wrapping_add(increase).to_le_bytes());
        }
    }
    data[LAST_UPDATE..LAST_UPDATE + 8].copy_from_slice(&timestamp.to_le_bytes());
    Ok(with_data(oracle, data, oracle.lamports))
}

fn project_token(
    base: &Bank,
    key: Pubkey,
    mint: Pubkey,
    authority: Pubkey,
    delta: i128,
) -> Result<Account, SpeculationError> {
    let row = owned(base, key, CLASSIC_TOKEN, 165, &[])?;
    let amount = dex::token_vault_amount(base, &key, &mint, &CLASSIC_TOKEN, Some(&authority))?;
    let native = u32::from_le_bytes(row.data[109..113].try_into().unwrap());
    if native != u32::from(mint == WSOL_MINT)
        || (native == 1
            && row
                .lamports
                .checked_sub(read_u64(&row.data, 113))
                .is_none_or(|v| v < amount))
    {
        return Err(SpeculationError::InvalidAccount(key));
    }
    let amount =
        u64::try_from(i128::from(amount) + delta).map_err(|_| SpeculationError::Arithmetic)?;
    let mut data = row.data.to_vec();
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    let lamports = if native == 0 {
        row.lamports
    } else {
        u64::try_from(i128::from(row.lamports) + delta).map_err(|_| SpeculationError::Arithmetic)?
    };
    Ok(with_data(row, data, lamports))
}

fn owned<'a>(
    bank: &'a Bank,
    key: Pubkey,
    owner: Pubkey,
    size: usize,
    discriminator: &[u8],
) -> Result<&'a Account, SpeculationError> {
    let account = bank
        .get(&key)
        .ok_or(SpeculationError::MissingAccount(key))?;
    if account.owner != owner
        || account.executable
        || account.data.len() != size
        || !account.data.starts_with(discriminator)
    {
        return Err(SpeculationError::InvalidAccount(key));
    }
    Ok(account)
}

fn with_data(old: &Account, data: Vec<u8>, lamports: u64) -> Account {
    Account::new(old.owner, data, lamports, old.executable)
}

fn read_key(data: &[u8], offset: usize) -> Pubkey {
    Pubkey::new_from_array(data[offset..offset + 32].try_into().unwrap())
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}



