use super::{
    MarketEffect, ProjectionScope, ResolvedWatchedTx, SpeculationError, owned, project_token,
    read_key, read_u64, with_data, writable,
};
use crate::{
    dex::raydium_clmm::{self, PROGRAM_ID},
    network::maintenance::CLASSIC_TOKEN,
    state::{Account, Bank, Clock, Pubkey},
};
use solana_message::compiled_instruction::CompiledInstruction;
use solana_pubkey::pubkey;
use std::collections::{BTreeMap, BTreeSet};

const SWAP: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];
const SWAP_V2: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];
const ROUTER_BASE_IN: [u8; 8] = [69, 125, 115, 218, 245, 186, 242, 196];
const POOL: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const CONFIG: [u8; 8] = [218, 244, 33, 104, 203, 203, 43, 111];
const OBSERVATION: [u8; 8] = [122, 174, 197, 53, 129, 9, 165, 132];
const TICK_ARRAY: [u8; 8] = [192, 155, 85, 205, 49, 249, 129, 42];
const BITMAP: [u8; 8] = [60, 150, 36, 219, 97, 128, 139, 153];
const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const MEMO: Pubkey = pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

struct Roles {
    payer: Pubkey,
    config: Pubkey,
    pool: Pubkey,
    user_in: Pubkey,
    user_out: Pubkey,
    vault_in: Pubkey,
    vault_out: Pubkey,
    mint_in: Pubkey,
    mint_out: Pubkey,
    observation: Pubkey,
    array_start: usize,
}

fn decode_exact_in(data: &[u8]) -> Result<(raydium_clmm::ExactInput, u64), SpeculationError> {
    if data.len() != 41 || !(data.starts_with(&SWAP) || data.starts_with(&SWAP_V2)) || data[40] != 1
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM exact-in ABI",
        ));
    }
    Ok((
        raydium_clmm::ExactInput {
            amount: read_u64(data, 8),
            sqrt_price_limit: u128::from_le_bytes(data[24..40].try_into().unwrap()),
        },
        read_u64(data, 16),
    ))
}

pub(super) fn project(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let data = &swap.data;
    let router = data.len() == 24 && data.starts_with(&ROUTER_BASE_IN);
    let exact_input = (!router).then(|| decode_exact_in(data)).transpose()?;
    let keys: Vec<_> = swap
        .accounts
        .iter()
        .map(|&index| {
            tx.keys
                .get(usize::from(index))
                .copied()
                .ok_or(SpeculationError::MalformedMessage)
        })
        .collect::<Result<_, _>>()?;
    let Some((input, minimum_out)) = exact_input else {
        return project_router(base, tx, swap, &keys, clock, scope);
    };
    let roles = {
        let [
            payer,
            config,
            pool,
            user_in,
            user_out,
            vault_in,
            vault_out,
            observation,
            token,
            ..,
        ] = keys.as_slice()
        else {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM swap account roles",
            ));
        };
        if *token != CLASSIC_TOKEN {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM legacy token program",
            ));
        }
        let (mint_in, mint_out, array_start) = if data.starts_with(&SWAP_V2) {
            let [token_2022, memo, mint_in, mint_out, ..] = &keys[9..] else {
                return Err(SpeculationError::UnsupportedInstruction(
                    "CLMM SwapV2 account roles",
                ));
            };
            check_token_programs(*token, *token_2022, *memo)?;
            (*mint_in, *mint_out, 13)
        } else {
            let in_row = owned(base, *vault_in, CLASSIC_TOKEN, 165, &[])?;
            let out_row = owned(base, *vault_out, CLASSIC_TOKEN, 165, &[])?;
            (read_key(&in_row.data, 0), read_key(&out_row.data, 0), 9)
        };
        Roles {
            payer: *payer,
            config: *config,
            pool: *pool,
            user_in: *user_in,
            user_out: *user_out,
            vault_in: *vault_in,
            vault_out: *vault_out,
            mint_in,
            mint_out,
            observation: *observation,
            array_start,
        }
    };
    if !tx.watched_writable.contains(&roles.pool)
        || [2, 3, 4, 5, 6, 7]
            .into_iter()
            .chain(roles.array_start..keys.len())
            .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
        || keys.iter().copied().collect::<BTreeSet<_>>().len() != keys.len()
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM account privilege or alias",
        ));
    }
    check_payer(base, tx, swap, roles.payer, scope)?;
    project_leg(base, roles, &keys, input, minimum_out, clock)
}

fn check_payer(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    payer: Pubkey,
    scope: ProjectionScope,
) -> Result<(), SpeculationError> {
    if !tx.is_swap_actor(usize::from(swap.accounts[0]), scope)
        || owned(base, payer, Pubkey::default(), 0, &[])?.lamports < 5_000
    {
        return Err(SpeculationError::InvalidAccount(payer));
    }
    Ok(())
}

fn project_router(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    keys: &[Pubkey],
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let [payer, user_in, mint_in, token, token_2022, memo, ..] = keys else {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM router account roles",
        ));
    };
    check_token_programs(*token, *token_2022, *memo)?;
    check_payer(base, tx, swap, *payer, scope)?;
    if [1, 2]
        .into_iter()
        .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM router source privilege",
        ));
    }

    let amount_in = read_u64(&swap.data, 8);
    let minimum_out = read_u64(&swap.data, 16);
    let mut amount = amount_in;
    let (mut user_in, mut mint_in) = (*user_in, *mint_in);
    let mut position = 6;
    let mut staged = None;
    let mut first_pool = None;
    let mut pool_watched = false;
    let mut market_keys = BTreeSet::new();
    let mut writes = BTreeMap::new();
    for _ in 0..3 {
        if position == keys.len() {
            break;
        }
        let [
            config,
            pool,
            user_out,
            vault_in,
            vault_out,
            mint_out,
            observation,
            ..,
        ] = &keys[position..]
        else {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM router leg roles",
            ));
        };
        let pages_at = position + 7;
        // AMM config begins the next leg. Accept the exact supported prefix
        // through its final TickArray/bitmap without skipping unknown rows.
        let end = keys[pages_at..]
            .iter()
            .position(|key| {
                base.get(key).is_some_and(|row| {
                    row.owner == PROGRAM_ID
                        && row.data.len() == 117
                        && row.data.starts_with(&CONFIG)
                })
            })
            .map_or(keys.len(), |index| pages_at + index);
        let aliases: BTreeSet<_> = [
            *payer,
            *config,
            *pool,
            user_in,
            *user_out,
            *vault_in,
            *vault_out,
            mint_in,
            *mint_out,
            *observation,
        ]
        .into_iter()
        .chain(keys[pages_at..end].iter().copied())
        .collect();
        if aliases.len() != 10 + end - pages_at
            || [1, 2, 3, 4, 6]
                .into_iter()
                .map(|offset| position + offset)
                .chain(pages_at..end)
                .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
        {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM router leg privilege or alias",
            ));
        }
        pool_watched |= tx.watched_writable.contains(pool);
        first_pool.get_or_insert(*pool);
        let leg = project_leg(
            staged.as_ref().unwrap_or(base),
            Roles {
                payer: *payer,
                config: *config,
                pool: *pool,
                user_in,
                user_out: *user_out,
                vault_in: *vault_in,
                vault_out: *vault_out,
                mint_in,
                mint_out: *mint_out,
                observation: *observation,
                array_start: 0,
            },
            &keys[pages_at..end],
            raydium_clmm::ExactInput {
                amount,
                sqrt_price_limit: 0,
            },
            0,
            clock,
        )?;
        if leg
            .market_keys
            .into_iter()
            .any(|key| !market_keys.insert(key))
        {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM router repeated market account",
            ));
        }
        writes.extend(leg.writes);
        (user_in, mint_in, amount, position) = (*user_out, *mint_out, leg.amount_out, end);
        if position < keys.len() {
            staged = Some(Bank::new(
                clock.slot,
                base.entries()
                    .map(|(key, row)| (*key, writes.get(key).unwrap_or(row).clone())),
            ));
        }
    }
    let pool = first_pool.ok_or(SpeculationError::UnsupportedInstruction(
        "CLMM router empty",
    ))?;
    if position != keys.len() || !pool_watched {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM router hop limit or unwatched pools",
        ));
    }
    if amount < minimum_out {
        return Err(SpeculationError::Slippage);
    }
    Ok(MarketEffect {
        pool,
        amount_in,
        amount_out: amount,
        market_keys: market_keys.into_iter().collect(),
        writes,
    })
}

fn check_token_programs(
    token: Pubkey,
    token_2022: Pubkey,
    memo: Pubkey,
) -> Result<(), SpeculationError> {
    if [token, token_2022, memo] != [CLASSIC_TOKEN, TOKEN_2022, MEMO] {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM token/memo program roles",
        ));
    }
    Ok(())
}

fn project_leg(
    base: &Bank,
    roles: Roles,
    keys: &[Pubkey],
    input: raydium_clmm::ExactInput,
    minimum_out: u64,
    clock: Clock,
) -> Result<MarketEffect, SpeculationError> {
    let amount_in = input.amount;
    let row = owned(base, roles.pool, PROGRAM_ID, 1_544, &POOL)?;
    let cfg = read_key(&row.data, 9);
    let mints = [read_key(&row.data, 73), read_key(&row.data, 105)];
    let vaults = [read_key(&row.data, 137), read_key(&row.data, 169)];
    let direction = usize::from(roles.mint_in != mints[0]);
    let seed_index = &row.data[391..393];
    let seed_index = if seed_index == [0, 0] {
        &[][..]
    } else {
        seed_index
    };
    let canonical = Pubkey::create_program_address(
        &[
            b"pool",
            cfg.as_ref(),
            mints[0].as_ref(),
            mints[1].as_ref(),
            seed_index,
            &row.data[8..9],
        ],
        &PROGRAM_ID,
    )
    .map_err(|_| SpeculationError::InvalidAccount(roles.pool))?;
    if roles.pool != canonical
        || cfg != roles.config
        || [roles.mint_in, roles.mint_out] != [mints[direction], mints[1 - direction]]
        || [roles.vault_in, roles.vault_out] != [vaults[direction], vaults[1 - direction]]
        || read_key(&row.data, 201) != roles.observation
    {
        return Err(SpeculationError::InvalidAccount(roles.pool));
    }
    owned(base, cfg, PROGRAM_ID, 117, &CONFIG)?;
    for mint in mints {
        let mint_row = base
            .get(&mint)
            .ok_or(SpeculationError::MissingAccount(mint))?;
        if mint_row.owner != CLASSIC_TOKEN {
            return Err(SpeculationError::UnsupportedInstruction(
                "CLMM Token-2022 projection",
            ));
        }
        owned(base, mint, CLASSIC_TOKEN, 82, &[])?;
    }
    let oracle = owned(base, roles.observation, PROGRAM_ID, 4_483, &OBSERVATION)?;
    if read_key(&oracle.data, 19) != roles.pool {
        return Err(SpeculationError::InvalidAccount(roles.observation));
    }
    let mut arrays = Vec::new();
    let mut bitmap = None;
    for &address in &keys[roles.array_start..] {
        let account = base
            .get(&address)
            .ok_or(SpeculationError::MissingAccount(address))?;
        match account.data.len() {
            10_240 => {
                owned(base, address, PROGRAM_ID, 10_240, &TICK_ARRAY)?;
                arrays.push(address);
            }
            1_832 if bitmap.is_none() => {
                owned(base, address, PROGRAM_ID, 1_832, &BITMAP)?;
                bitmap = Some(address);
            }
            _ => return Err(SpeculationError::InvalidAccount(address)),
        }
    }
    if roles.array_start == 9 && keys.get(9) != arrays.first() {
        return Err(SpeculationError::UnsupportedInstruction(
            "CLMM legacy first array",
        ));
    }
    let projection = raydium_clmm::project_exact_in(
        base,
        roles.pool,
        roles.mint_in,
        input,
        &arrays,
        bitmap,
        clock,
    )?;
    if projection.quote.amount_out < minimum_out {
        return Err(SpeculationError::Slippage);
    }
    let start_tick = i32::from_le_bytes(row.data[269..273].try_into().unwrap());
    let observation = observe(
        oracle,
        roles.observation,
        clock,
        start_tick,
        projection.end_tick,
    )?;
    let in_delta = i128::from(amount_in);
    let out_delta = i128::from(projection.quote.amount_out);
    let mut writes = BTreeMap::from([
        (
            roles.pool,
            with_data(row, projection.pool_data, row.lamports),
        ),
        (roles.observation, observation),
        (
            roles.vault_in,
            project_token(base, roles.vault_in, roles.mint_in, roles.pool, in_delta)?,
        ),
        (
            roles.vault_out,
            project_token(
                base,
                roles.vault_out,
                roles.mint_out,
                roles.pool,
                -out_delta,
            )?,
        ),
        (
            roles.user_in,
            project_token(base, roles.user_in, roles.mint_in, roles.payer, -in_delta)?,
        ),
        (
            roles.user_out,
            project_token(base, roles.user_out, roles.mint_out, roles.payer, out_delta)?,
        ),
    ]);
    let mut market_keys = vec![
        roles.pool,
        roles.observation,
        roles.vault_in,
        roles.vault_out,
    ];
    market_keys.extend(arrays);
    market_keys.extend(bitmap);
    for (address, data) in projection.tick_arrays {
        let before = base
            .get(&address)
            .ok_or(SpeculationError::MissingAccount(address))?;
        writes.insert(address, with_data(before, data, before.lamports));
    }
    Ok(MarketEffect {
        pool: roles.pool,
        amount_in,
        amount_out: projection.quote.amount_out,
        market_keys,
        writes,
    })
}

fn observe(
    oracle: &Account,
    key: Pubkey,
    clock: Clock,
    start_tick: i32,
    end_tick: i32,
) -> Result<Account, SpeculationError> {
    let mut data = oracle.data.to_vec();
    let index = usize::from(u16::from_le_bytes(data[17..19].try_into().unwrap()));
    if index >= 100 || data[8] > 1 {
        return Err(SpeculationError::InvalidAccount(key));
    }
    if start_tick != end_tick {
        let timestamp =
            u32::try_from(clock.unix_timestamp).map_err(|_| SpeculationError::Arithmetic)?;
        let field = 51 + index * 44;
        if data[8] == 0 {
            data[8] = 1;
            data[field..field + 4].copy_from_slice(&timestamp.to_le_bytes());
            data[field + 4..field + 12].fill(0);
        } else {
            let prior_time = u32::from_le_bytes(data[field..field + 4].try_into().unwrap());
            let elapsed = timestamp.saturating_sub(prior_time);
            if elapsed >= 15 {
                let prior_cumulative =
                    i64::from_le_bytes(data[field + 4..field + 12].try_into().unwrap());
                let next_index = (index + 1) % 100;
                let next = 51 + next_index * 44;
                let cumulative = prior_cumulative
                    .wrapping_add(i64::from(start_tick).saturating_mul(i64::from(elapsed)));
                data[17..19].copy_from_slice(&(next_index as u16).to_le_bytes());
                data[next..next + 4].copy_from_slice(&timestamp.to_le_bytes());
                data[next + 4..next + 12].copy_from_slice(&cumulative.to_le_bytes());
            }
        }
    }
    Ok(with_data(oracle, data, oracle.lamports))
}


