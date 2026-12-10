//! Ephemeral wallet and lookup-table data for a non-submitting market probe.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};

use solana_message::AddressLookupTableAccount;
use solana_pubkey::pubkey;
use spl_token_2022_interface::{
    extension::{
        BaseStateWithExtensions, BaseStateWithExtensionsMut, ExtensionType, StateWithExtensions,
        StateWithExtensionsMut,
        account_len::{
            try_calculate_account_len_from_mint_data, try_for_each_required_init_account_extension,
        },
    },
    state::{Account as TokenAccount, AccountState, Mint},
};

use crate::{
    dex::{self, QuoteError, pumpswap},
    state::{Account, Bank, Pubkey},
    tx::builder::{associated_token_address, pump_volume_address},
};

use super::maintenance::{CLASSIC_TOKEN, TOKEN_2022, WSOL_MINT};

type AnyError = Box<dyn Error + Send + Sync>;
const SYSTEM: Pubkey = pubkey!("11111111111111111111111111111111");
const SYSVAR: Pubkey = pubkey!("Sysvar1111111111111111111111111111111111111");
const NATIVE_BALANCE: u64 = 1_000_000_000;
const MODELED_ACCOUNT_LAMPORTS: u64 = 10_000_000;
const CLASSIC_ACCOUNT_LEN: usize = 165;
const USER_VOLUME_DISCRIMINATOR: [u8; 8] = [86, 255, 112, 14, 102, 53, 154, 250];

fn insert_local(
    rows: &mut BTreeMap<Pubkey, Account>,
    table: Pubkey,
    address: Pubkey,
    account: Account,
) -> Result<(), AnyError> {
    if address == table || rows.contains_key(&address) {
        return Err(format!("probe wallet address collides with existing state: {address}").into());
    }
    rows.insert(address, account);
    Ok(())
}

fn token_account(
    bank: &Bank,
    payer: Pubkey,
    mint: Pubkey,
    program: Pubkey,
    amount: u64,
) -> Result<Account, AnyError> {
    let mint_data = &bank
        .get(&mint)
        .ok_or(QuoteError::MissingAccount(mint))?
        .data;
    let space = match program {
        CLASSIC_TOKEN => CLASSIC_ACCOUNT_LEN,
        TOKEN_2022 => {
            try_calculate_account_len_from_mint_data(mint_data, &[ExtensionType::ImmutableOwner])?
        }
        _ => return Err(QuoteError::InvalidAccount(mint).into()),
    };
    let mut data = vec![0; space];
    let mut token = StateWithExtensionsMut::<TokenAccount>::unpack_uninitialized(&mut data)?;
    if program == TOKEN_2022 {
        let mint = StateWithExtensions::<Mint>::unpack(mint_data)?;
        try_for_each_required_init_account_extension(mint.get_tlv_data(), |extension| {
            token.init_account_extension_from_type(extension)
        })?;
        token.init_account_extension_from_type(ExtensionType::ImmutableOwner)?;
        token.init_account_type()?;
    }
    token.base.mint = mint.to_bytes().into();
    token.base.owner = payer.to_bytes().into();
    token.base.amount = amount;
    token.base.state = AccountState::Initialized;
    let mut lamports = MODELED_ACCOUNT_LAMPORTS;
    if mint == WSOL_MINT {
        token.base.is_native = Some(MODELED_ACCOUNT_LAMPORTS).into();
        lamports = lamports
            .checked_add(amount)
            .ok_or("probe WSOL balance overflow")?;
    }
    token.pack_base();
    Ok(Account::new(program, data, lamports, false))
}

/// Preserve all market rows. Add only payer-owned local state and return a
/// modeled ALT that never enters the bank or needs an on-chain account.
pub fn project(
    bank: Bank,
    pools: &[Pubkey],
    mints: &[Pubkey],
    payer: Pubkey,
    table: Pubkey,
    max_wsol: u64,
) -> Result<(Bank, AddressLookupTableAccount, u64), AnyError> {
    if payer == SYSTEM || table == SYSTEM || payer == table || bank.get(&table).is_some() {
        return Err("invalid or occupied probe wallet/lookup table address".into());
    }
    let mut rows: BTreeMap<_, _> = bank
        .entries()
        .map(|(key, row)| (*key, row.clone()))
        .collect();
    insert_local(
        &mut rows,
        table,
        payer,
        Account::new(SYSTEM, Vec::new(), NATIVE_BALANCE, false),
    )?;
    let mints: BTreeSet<_> = mints.iter().copied().chain([WSOL_MINT]).collect();
    for mint in mints {
        let program = dex::check_mint(&bank, &mint)?.program;
        let amount = if mint == WSOL_MINT { max_wsol } else { 0 };
        let token = token_account(&bank, payer, mint, program, amount)?;
        insert_local(
            &mut rows,
            table,
            associated_token_address(payer, mint, program),
            token,
        )?;
    }
    let mut pump_volume_needed = false;
    for pool in pools {
        let row = bank.get(pool).ok_or(QuoteError::MissingAccount(*pool))?;
        pump_volume_needed |= row.owner == pumpswap::PROGRAM_ID;
    }
    if pump_volume_needed {
        let mut data = vec![0; 137];
        data[..8].copy_from_slice(&USER_VOLUME_DISCRIMINATOR);
        data[8..40].copy_from_slice(payer.as_ref());
        insert_local(
            &mut rows,
            table,
            pump_volume_address(payer),
            Account::new(pumpswap::PROGRAM_ID, data, MODELED_ACCOUNT_LAMPORTS, false),
        )?;
    }
    let addresses: Vec<_> = rows
        .iter()
        .filter_map(|(&key, row)| {
            (key != payer && !row.executable && row.owner != SYSVAR).then_some(key)
        })
        .collect();
    if addresses.is_empty() || addresses.len() > 256 {
        return Err("probe ALT is empty or exceeds 256 addresses".into());
    }
    let slot = bank.slot();
    let warmed_clmm = bank.raydium_clmm.into_inner();
    let projected = Bank::new(slot, rows);
    if let Some(cache) = warmed_clmm {
        projected
            .raydium_clmm
            .set(cache)
            .map_err(|_| "probe CLMM cache is already initialized")?;
    }
    Ok((
        projected,
        AddressLookupTableAccount {
            key: table,
            addresses,
        },
        NATIVE_BALANCE,
    ))
}


