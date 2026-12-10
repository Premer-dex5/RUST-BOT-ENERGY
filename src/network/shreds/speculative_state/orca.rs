use super::*;
use crate::dex::orca_whirlpool::{PROGRAM_ID, project_fixed_step, resolve_projection_arrays};

const SWAP: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];
const SWAP_V2: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];
const MEMO: Pubkey = pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
const V2_BASE_ACCOUNTS: usize = 15;
const SUPPLEMENTAL_TICK_ARRAYS: u8 = 6;
const MAX_SUPPLEMENTAL_ARRAYS: u8 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SwapLayout {
    Legacy,
    V2,
    V2Supplemental,
}

fn decode_swap_layout(data: &[u8], accounts: usize) -> Result<SwapLayout, SpeculationError> {
    if data.len() == 42 && accounts == 11 && data.starts_with(&SWAP) {
        return Ok(SwapLayout::Legacy);
    }
    if !data.starts_with(&SWAP_V2) {
        return Err(SpeculationError::UnsupportedInstruction("Orca swap ABI"));
    }
    // Borsh Option<RemainingAccountsInfo>: the Some payload is a u32-length
    // vector of (AccountsType, u8 count). Only one tick-array slice is modeled.
    match data.get(42..) {
        Some([0]) if accounts == V2_BASE_ACCOUNTS => Ok(SwapLayout::V2),
        Some([1, 1, 0, 0, 0, SUPPLEMENTAL_TICK_ARRAYS, count])
            if (1..=MAX_SUPPLEMENTAL_ARRAYS).contains(count)
                && accounts == V2_BASE_ACCOUNTS + usize::from(*count) =>
        {
            Ok(SwapLayout::V2Supplemental)
        }
        _ => Err(SpeculationError::UnsupportedInstruction(
            "Orca SwapV2 remaining accounts ABI",
        )),
    }
}

pub(super) fn project(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let data = &swap.data;
    let layout = decode_swap_layout(data, swap.accounts.len())?;
    let v2 = layout != SwapLayout::Legacy;
    let supplemental = layout == SwapLayout::V2Supplemental;
    if data[40] != 1 || data[41] > 1 {
        return Err(SpeculationError::UnsupportedInstruction(
            "Orca swap must specify an exact input",
        ));
    }
    let key = |i: usize| tx.keys[usize::from(swap.accounts[i])];
    if v2 && [key(0), key(1)].contains(&TOKEN_2022) {
        return Err(SpeculationError::UnsupportedInstruction(
            "Orca Token-2022 swap projection",
        ));
    }
    let pool_at = if v2 { 4 } else { 2 };
    let user_at = if v2 { 7 } else { 3 };
    let payer = key(pool_at - 1);
    let pool = key(pool_at);
    let user = [key(user_at), key(user_at + 2)];
    let vaults = [key(user_at + 1), key(user_at + 3)];
    let arrays = [key(user_at + 4), key(user_at + 5), key(user_at + 6)];
    let oracle = key(user_at + 7);
    let non_array_roles = [payer, pool, user[0], user[1], vaults[0], vaults[1], oracle];
    let array_positions = (user_at + 4..user_at + 7).chain(V2_BASE_ACCOUNTS..swap.accounts.len());
    let oracle_pda = Pubkey::try_find_program_address(&[b"oracle", pool.as_ref()], &PROGRAM_ID)
        .ok_or(SpeculationError::InvalidAccount(pool))?
        .0;
    if key(0) != CLASSIC_TOKEN
        || (v2 && (key(1) != CLASSIC_TOKEN || key(2) != MEMO))
        || !tx.watched_writable.contains(&pool)
        || !tx.is_swap_actor(usize::from(swap.accounts[pool_at - 1]), scope)
        || std::iter::once(pool_at)
            .chain(user_at..user_at + 7)
            .chain(V2_BASE_ACCOUNTS..swap.accounts.len())
            .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
        || (v2 && !writable(tx.message, usize::from(swap.accounts[user_at + 7])))
        || non_array_roles.into_iter().collect::<BTreeSet<_>>().len() != non_array_roles.len()
        || array_positions
            .clone()
            .any(|i| non_array_roles.contains(&key(i)))
        || (!supplemental && arrays.into_iter().collect::<BTreeSet<_>>().len() != arrays.len())
        || oracle != oracle_pda
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "Orca account roles",
        ));
    }
    if scope == ProjectionScope::ExactPredecessor
        && owned(base, payer, Pubkey::default(), 0, &[])?.lamports < 5_000
    {
        return Err(SpeculationError::InvalidAccount(payer));
    }
    if base
        .get(&oracle)
        .is_some_and(|row| row.owner != Pubkey::default() || !row.data.is_empty() || row.executable)
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "Orca initialized oracle",
        ));
    }
    let timestamp =
        u64::try_from(clock.unix_timestamp).map_err(|_| SpeculationError::Arithmetic)?;
    let amount_in = read_u64(data, 8);
    let min_out = read_u64(data, 16);
    let limit = u128::from_le_bytes(data[24..40].try_into().unwrap());
    let a_to_b = data[41] == 1;
    let mut market_keys = vec![pool, vaults[0], vaults[1]];
    let arrays = if supplemental {
        let supplied: Vec<_> = array_positions.map(key).collect();
        let selected = resolve_projection_arrays(base, pool, &supplied, a_to_b)?;
        market_keys.extend(supplied);
        market_keys.extend([key(5), key(6), oracle]);
        selected
    } else {
        arrays
    };
    let update = project_fixed_step(base, pool, arrays, a_to_b, amount_in, limit, timestamp)?;
    if update.vaults != vaults || (v2 && update.mints != [key(5), key(6)]) {
        return Err(SpeculationError::InvalidAccount(pool));
    }
    if update.amount_out < min_out {
        return Err(SpeculationError::Slippage);
    }
    if v2 || scope != ProjectionScope::ExactPredecessor {
        for mint in update.mints {
            if dex::check_mint(base, &mint)?.program != CLASSIC_TOKEN {
                return Err(SpeculationError::InvalidAccount(mint));
            }
        }
    }
    let pool_row = base
        .get(&pool)
        .ok_or(SpeculationError::MissingAccount(pool))?;
    let mut writes = BTreeMap::from([(
        pool,
        with_data(pool_row, update.pool_data, pool_row.lamports),
    )]);
    let input = usize::from(!a_to_b);
    for i in [0, 1] {
        let delta = if i == input {
            i128::from(amount_in)
        } else {
            -i128::from(update.amount_out)
        };
        writes.insert(
            vaults[i],
            project_token(base, vaults[i], update.mints[i], pool, delta)?,
        );
        if scope == ProjectionScope::ExactPredecessor {
            writes.insert(
                user[i],
                project_token(base, user[i], update.mints[i], payer, -delta)?,
            );
        }
    }
    Ok(MarketEffect {
        pool,
        amount_in,
        amount_out: update.amount_out,
        market_keys,
        writes,
    })
}


