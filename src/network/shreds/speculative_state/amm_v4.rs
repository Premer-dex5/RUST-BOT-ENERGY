//! Raydium AMM v4's verified SwapOnly variants. Current on-chain swap
//! instructions use the vault/PnL curve and do not increment the deprecated
//! swap counters or run OpenBook CPI. The legacy ABI still binds its accounts.

use super::{
    Bank, Clock, CompiledInstruction, MarketEffect, ProjectionScope, Pubkey, ResolvedWatchedTx,
    SpeculationError, owned, project_token, read_key, read_u64, with_data, writable,
};
use crate::{dex::raydium_cpmm, network::maintenance::CLASSIC_TOKEN};
use solana_pubkey::pubkey;
use std::{collections::BTreeMap, sync::OnceLock};

const PROGRAM: Pubkey = raydium_cpmm::AMM_V4_PROGRAM_ID;
const OPENBOOK: Pubkey = pubkey!("srmqPvymJeFKQ4zGQed1GFppgkRHL9kaELCbyksJtPX");
const SERUM: Pubkey = pubkey!("9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin");

pub(super) fn project(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let (legacy, exact_out) = match (swap.data.as_slice(), swap.accounts.len()) {
        ([tag @ (9 | 11), first @ ..], 17) if first.len() == 16 => (true, *tag == 11),
        ([tag @ (16 | 17), first @ ..], 8) if first.len() == 16 => (false, *tag == 17),
        _ => return Err(SpeculationError::UnsupportedInstruction("AMM v4 swap ABI")),
    };
    let (vault_index, source_index) = if legacy { (4, 14) } else { (3, 5) };
    let position = |role: usize| usize::from(swap.accounts[role]);
    let key = |role| tx.keys[position(role)];
    let pool = key(1);
    let authority = key(2);
    let vaults = [key(vault_index), key(vault_index + 1)];
    let source = key(source_index);
    let destination = key(source_index + 1);
    let payer = key(source_index + 2);
    if key(0) != CLASSIC_TOKEN
        || !tx.watched_writable.contains(&pool)
        || !tx.is_swap_actor(position(source_index + 2), scope)
        || [
            1,
            vault_index,
            vault_index + 1,
            source_index,
            source_index + 1,
        ]
        .into_iter()
        .any(|role| !writable(tx.message, position(role)))
        || swap
            .accounts
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != swap.accounts.len()
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "AMM v4 account roles",
        ));
    }
    if owned(base, payer, Pubkey::default(), 0, &[])?.lamports < 5_000 {
        return Err(SpeculationError::InvalidAccount(payer));
    }
    let pool_row = owned(base, pool, PROGRAM, 752, &[])?;
    let state = &pool_row.data;
    if read_u64(state, 0) != 6 {
        return Err(SpeculationError::UnsupportedInstruction(
            "AMM v4 requires SwapOnly status",
        ));
    }
    static AUTHORITY: OnceLock<(Pubkey, u8)> = OnceLock::new();
    let (canonical, bump) =
        *AUTHORITY.get_or_init(|| Pubkey::find_program_address(&[b"amm authority"], &PROGRAM));
    let mints = [read_key(state, 400), read_key(state, 432)];
    if authority != canonical
        || read_u64(state, 8) != u64::from(bump)
        || vaults != [read_key(state, 336), read_key(state, 368)]
    {
        return Err(SpeculationError::InvalidAccount(pool));
    }
    if legacy {
        check_legacy_closure(base, state, mints, &key)?;
    }
    let mint_in = read_key(&owned(base, source, CLASSIC_TOKEN, 165, &[])?.data, 0);
    let side = if mint_in == mints[0] {
        0
    } else if mint_in == mints[1] {
        1
    } else {
        return Err(SpeculationError::InvalidAccount(source));
    };
    let mint_out = mints[1 - side];
    let first = read_u64(&swap.data, 1);
    let second = read_u64(&swap.data, 9);
    let amount = if exact_out { second } else { first };
    let quote = raydium_cpmm::amm_v4_swap_quote(base, pool, mint_in, amount, exact_out, legacy)?;
    if (exact_out && quote.amount_in > first) || (!exact_out && quote.amount_out < second) {
        return Err(SpeculationError::Slippage);
    }

    let mut next = state.to_vec();
    next[736..744].copy_from_slice(&clock.epoch.to_le_bytes());
    let input = i128::from(quote.amount_in);
    let output = i128::from(quote.amount_out);
    let writes = BTreeMap::from([
        (pool, with_data(pool_row, next, pool_row.lamports)),
        (
            vaults[side],
            project_token(base, vaults[side], mint_in, authority, input)?,
        ),
        (
            vaults[1 - side],
            project_token(base, vaults[1 - side], mint_out, authority, -output)?,
        ),
        (source, project_token(base, source, mint_in, payer, -input)?),
        (
            destination,
            project_token(base, destination, mint_out, payer, output)?,
        ),
    ]);
    Ok(MarketEffect {
        pool,
        amount_in: quote.amount_in,
        amount_out: quote.amount_out,
        market_keys: vec![pool, vaults[0], vaults[1]],
        writes,
    })
}

fn check_legacy_closure(
    bank: &Bank,
    state: &[u8],
    mints: [Pubkey; 2],
    key: &impl Fn(usize) -> Pubkey,
) -> Result<(), SpeculationError> {
    let market = key(7);
    let program = key(6);
    if key(3) != read_key(state, 496)
        || market != read_key(state, 528)
        || program != read_key(state, 560)
        || ![OPENBOOK, SERUM].contains(&program)
    {
        return Err(SpeculationError::InvalidAccount(market));
    }
    let book = book_row(bank, market, program, 388, 3)?;
    if read_key(book, 13) != market || [read_key(book, 53), read_key(book, 85)] != mints {
        return Err(SpeculationError::InvalidAccount(market));
    }
    let signer = Pubkey::create_program_address(&[market.as_ref(), &book[45..53]], &program)
        .map_err(|_| SpeculationError::InvalidAccount(market))?;
    if key(13) != signer {
        return Err(SpeculationError::InvalidAccount(key(13)));
    }
    for (role, offset, flag) in [(8, 285, 33), (9, 317, 65), (10, 253, 17)] {
        let account = key(role);
        if account != read_key(book, offset) {
            return Err(SpeculationError::InvalidAccount(account));
        }
        book_row(bank, account, program, 20, flag)?;
    }
    for (side, offset) in [117, 165].into_iter().enumerate() {
        let account = key(11 + side);
        if account != read_key(book, offset) {
            return Err(SpeculationError::InvalidAccount(account));
        }
        project_token(bank, account, mints[side], signer, 0)?;
    }
    Ok(())
}

fn book_row(
    bank: &Bank,
    key: Pubkey,
    program: Pubkey,
    minimum_size: usize,
    flag: u64,
) -> Result<&[u8], SpeculationError> {
    let row = bank
        .get(&key)
        .ok_or(SpeculationError::MissingAccount(key))?;
    if row.owner != program
        || row.executable
        || row.data.len() < minimum_size
        || !row.data.starts_with(b"serum")
        || !row.data.ends_with(b"padding")
        || read_u64(&row.data, 5) != flag
    {
        return Err(SpeculationError::InvalidAccount(key));
    }
    Ok(&row.data)
}

