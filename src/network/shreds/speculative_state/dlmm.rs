use super::*;
use crate::dex::meteora_dlmm::{PROGRAM_ID, project_bins, validate_projection_extras};

const SWAP: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];
const SWAP2: [u8; 8] = [65, 75, 63, 76, 235, 91, 91, 136];
const ORACLE: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];
const MEMO: Pubkey = pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

pub(super) fn project(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let data = &swap.data;
    let v2 = if data.len() == 24 && swap.accounts.len() == 16 && data.starts_with(&SWAP) {
        false
    } else if swap.accounts.len() > 16 && data.starts_with(&SWAP2) {
        validate_swap2_hook_slices(data.get(24..).unwrap_or_default())?;
        true
    } else {
        return Err(SpeculationError::UnsupportedInstruction("DLMM swap ABI"));
    };
    let key = |i: usize| tx.keys[usize::from(swap.accounts[i])];
    let [
        pool,
        x,
        y,
        source,
        destination,
        mint_x,
        mint_y,
        oracle,
        payer,
    ] = [0, 2, 3, 4, 5, 6, 7, 8, 10].map(key);
    let array_at = if v2 { 16 } else { 15 };
    let array = key(array_at);
    let bitmap = (key(1) != PROGRAM_ID).then(|| key(1));
    let event_authority = Pubkey::try_find_program_address(&[b"__event_authority"], &PROGRAM_ID)
        .ok_or(SpeculationError::InvalidAccount(pool))?
        .0;
    let distinct = [
        pool,
        x,
        y,
        source,
        destination,
        mint_x,
        mint_y,
        oracle,
        payer,
        array,
    ];
    let mut keys: BTreeSet<_> = distinct.into_iter().collect();
    if bitmap.is_some_and(|address| {
        !v2 || !writable(tx.message, usize::from(swap.accounts[1])) || !keys.insert(address)
    }) || key(9) != PROGRAM_ID
        || key(11) != CLASSIC_TOKEN
        || key(12) != CLASSIC_TOKEN
        || (v2 && key(13) != MEMO)
        || key(array_at - 2) != event_authority
        || key(array_at - 1) != PROGRAM_ID
        || !tx.watched_writable.contains(&pool)
        || !tx.is_swap_actor(usize::from(swap.accounts[10]), scope)
        || [0, 2, 3, 4, 5, 8]
            .into_iter()
            .any(|i| !writable(tx.message, usize::from(swap.accounts[i])))
        || keys.len() != distinct.len() + usize::from(bitmap.is_some())
        || (array_at..swap.accounts.len()).any(|i| {
            !writable(tx.message, usize::from(swap.accounts[i]))
                || (i != array_at && !keys.insert(key(i)))
        })
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "DLMM account roles or token program",
        ));
    }
    if owned(base, payer, Pubkey::default(), 0, &[])?.lamports < 5_000 {
        return Err(SpeculationError::InvalidAccount(payer));
    }
    let source_row = owned(base, source, CLASSIC_TOKEN, 165, &[])?;
    let mint_in = read_key(&source_row.data, 0);
    if bitmap.is_some() || swap.accounts.len() > array_at + 1 {
        validate_projection_extras(
            base,
            pool,
            mint_in,
            bitmap,
            (array_at + 1..swap.accounts.len()).map(key),
        )?;
    }
    let amount_in = read_u64(data, 8);
    let update = project_bins(base, pool, array, mint_in, amount_in, clock.unix_timestamp)?;
    let oracle_pda = Pubkey::try_find_program_address(&[b"oracle", pool.as_ref()], &PROGRAM_ID)
        .ok_or(SpeculationError::InvalidAccount(pool))?
        .0;
    if update.mints != [mint_x, mint_y]
        || update.vaults != [x, y]
        || update.oracle != oracle
        || oracle != oracle_pda
    {
        return Err(SpeculationError::InvalidAccount(pool));
    }
    if update.amount_out < read_u64(data, 16) {
        return Err(SpeculationError::Slippage);
    }
    for mint in [mint_x, mint_y] {
        if owned(base, mint, CLASSIC_TOKEN, 82, &[])?.data[45] != 1 {
            return Err(SpeculationError::InvalidAccount(mint));
        }
    }
    let (vault_in, vault_out, mint_out) = if mint_in == mint_x {
        (x, y, mint_y)
    } else {
        (y, x, mint_x)
    };
    let pool_row = base
        .get(&pool)
        .ok_or(SpeculationError::MissingAccount(pool))?;
    let array_row = base
        .get(&array)
        .ok_or(SpeculationError::MissingAccount(array))?;
    let input = i128::from(amount_in);
    let output = i128::from(update.amount_out);
    let writes = BTreeMap::from([
        (
            pool,
            with_data(pool_row, update.pool_data, pool_row.lamports),
        ),
        (
            array,
            with_data(array_row, update.array_data, array_row.lamports),
        ),
        (
            oracle,
            project_observation(
                base,
                oracle,
                update.initial_bin,
                clock.unix_timestamp,
                update.crossed_bin,
            )?,
        ),
        (
            vault_in,
            project_token(base, vault_in, mint_in, pool, input)?,
        ),
        (
            vault_out,
            project_token(base, vault_out, mint_out, pool, -output)?,
        ),
        (source, project_token(base, source, mint_in, payer, -input)?),
        (
            destination,
            project_token(base, destination, mint_out, payer, output)?,
        ),
    ]);
    Ok(MarketEffect {
        pool,
        amount_in,
        amount_out: update.amount_out,
        market_keys: vec![pool, array, oracle, vault_in, vault_out],
        writes,
    })
}

fn validate_swap2_hook_slices(data: &[u8]) -> Result<(), SpeculationError> {
    let malformed = SpeculationError::UnsupportedInstruction("DLMM Swap2 remaining-account slices");
    let (length, slices) = data.split_first_chunk::<4>().ok_or(malformed.clone())?;
    let count = u32::from_le_bytes(*length);
    if count > 2 || slices.len() != count as usize * 2 {
        return Err(malformed);
    }
    // The Swap2 SDK emits both TransferHookX and TransferHookY slices even
    // when both are empty. Borsh stores each unit enum tag and length as u8.
    let mut seen = [false; 2];
    for slice in slices.chunks_exact(2) {
        let Some(previous) = seen.get_mut(usize::from(slice[0])) else {
            return Err(malformed);
        };
        if *previous {
            return Err(malformed);
        }
        *previous = true;
        if slice[1] != 0 {
            return Err(SpeculationError::UnsupportedInstruction(
                "DLMM Swap2 transfer-hook execution is unverified",
            ));
        }
    }
    Ok(())
}

fn project_observation(
    base: &Bank,
    key: Pubkey,
    active_bin: i32,
    timestamp: i64,
    crossed_bin: bool,
) -> Result<Account, SpeculationError> {
    const DEFAULT_SAMPLES: usize = 100;
    const SAMPLE_BYTES: usize = 32;
    const SAMPLE_LIFETIME: i64 = 120;
    let row = owned(
        base,
        key,
        PROGRAM_ID,
        32 + DEFAULT_SAMPLES * SAMPLE_BYTES,
        &ORACLE,
    )?;
    let index = read_u64(&row.data, 8);
    let active = read_u64(&row.data, 16);
    let length = read_u64(&row.data, 24);
    if index >= length || active == 0 || active > length || length != DEFAULT_SAMPLES as u64 {
        return Err(SpeculationError::InvalidAccount(key));
    }
    let at = 32 + index as usize * SAMPLE_BYTES;
    let created = i64::from_le_bytes(row.data[at + 16..at + 24].try_into().unwrap());
    let last = i64::from_le_bytes(row.data[at + 24..at + 32].try_into().unwrap());
    if created <= 0 || created > last || last > timestamp {
        return Err(SpeculationError::InvalidAccount(key));
    }
    let cumulative = i128::from_le_bytes(row.data[at..at + 16].try_into().unwrap())
        .checked_add(i128::from(active_bin) * i128::from(timestamp - last))
        .ok_or(SpeculationError::Arithmetic)?;
    let mut data = row.data.to_vec();
    let at = if timestamp - created >= SAMPLE_LIFETIME {
        if !crossed_bin || active != length {
            return Err(SpeculationError::UnsupportedInstruction(
                "DLMM oracle sample rollover outside the verified full ring",
            ));
        }
        let next = (index + 1) % length;
        data[8..16].copy_from_slice(&next.to_le_bytes());
        let at = 32 + next as usize * SAMPLE_BYTES;
        data[at + 16..at + 24].copy_from_slice(&timestamp.to_le_bytes());
        at
    } else {
        at
    };
    data[at..at + 16].copy_from_slice(&cumulative.to_le_bytes());
    data[at + 24..at + 32].copy_from_slice(&timestamp.to_le_bytes());
    Ok(with_data(row, data, row.lamports))
}


