//! Classic SPL, no-creator/no-cashback PumpSwap trades. v1 transfers the
//! protocol fee out immediately. v2 retains it, less buyback, and decreases the
//! signed virtual quote reserve by that same amount. Account creation, volume
//! tracking, boosts and Token-2022 extensions require separate proofs.

use super::{
    Bank, Clock, CompiledInstruction, MarketEffect, ProjectionScope, Pubkey, ResolvedWatchedTx,
    SpeculationError, owned, project_token, read_key, read_u64, with_data, writable,
};
use crate::{
    dex::pumpswap::{self, SwapAmount},
    network::maintenance::{CLASSIC_TOKEN, WSOL_MINT},
    tx::builder::{associated_token_address, pump_volume_address},
};
use solana_pubkey::pubkey;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

const PROGRAM: Pubkey = pumpswap::PROGRAM_ID;
const SYS: Pubkey = Pubkey::new_from_array([0; 32]);
const ATA: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const GLOBAL: Pubkey = pubkey!("ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw");
const GLOBAL_DISC: [u8; 8] = [149, 8, 156, 202, 160, 252, 176, 217];
const FEE_PROGRAM: Pubkey = pubkey!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");
const FEE_CONFIG: Pubkey = pubkey!("5PHirr8joyTMp9JMm6nW7hNDVyEYdkzDqazxPD7RaTjx");
const POOL_DISC: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
const USER_VOLUME: [u8; 8] = [86, 255, 112, 14, 102, 53, 154, 250];
const GLOBAL_VOLUME: [u8; 8] = [202, 42, 246, 43, 142, 190, 30, 255];
const BUY: [u8; 8] = [102, 6, 61, 18, 1, 218, 235, 234];
const SELL: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
const BUY_V2: [u8; 8] = [184, 23, 238, 97, 103, 197, 211, 61];
const BUY_QUOTE_V2: [u8; 8] = [194, 171, 28, 70, 104, 77, 91, 47];
const SELL_V2: [u8; 8] = [93, 246, 130, 60, 231, 233, 64, 178];

pub(super) fn project(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    _clock: Clock,
    scope: ProjectionScope,
) -> Result<MarketEffect, SpeculationError> {
    let (version2, buying, exact_out) =
        match (swap.data.get(..8), swap.data.len(), swap.accounts.len()) {
            (Some(discriminator), 25, 25) if discriminator == BUY && swap.data[24] == 0 => {
                (false, true, true)
            }
            (Some(discriminator), 24, 23) if discriminator == SELL => (false, false, false),
            (Some(discriminator), 24, 17) if discriminator == BUY_V2 => (true, true, true),
            (Some(discriminator), 24, 17) if discriminator == BUY_QUOTE_V2 => (true, true, false),
            (Some(discriminator), 24, 17) if discriminator == SELL_V2 => (true, false, false),
            _ => {
                return Err(SpeculationError::UnsupportedInstruction(
                    "PumpSwap swap ABI or volume tracking",
                ));
            }
        };
    let position = |role: usize| usize::from(swap.accounts[role]);
    let key = |role| tx.keys[position(role)];
    let pool = key(0);
    let payer = key(1);
    let base_mint = key(3);
    let quote_mint = key(4);
    let user_base = key(5);
    let user_quote = key(6);
    let base_vault = key(7);
    let quote_vault = key(8);
    if key(2) != GLOBAL
        || quote_mint != WSOL_MINT
        || base_mint == quote_mint
        || !tx.watched_writable.contains(&pool)
        || !tx.is_swap_actor(position(1), scope)
        || [0, 5, 6, 7, 8]
            .into_iter()
            .any(|role| !writable(tx.message, position(role)))
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "PumpSwap account roles or quote mint",
        ));
    }
    if owned(base, payer, SYS, 0, &[])?.lamports < 5_000 {
        return Err(SpeculationError::InvalidAccount(payer));
    }
    let pool_row = owned(base, pool, PROGRAM, 301, &POOL_DISC)?;
    let state = &pool_row.data;
    let virtual_quote = i128::from_le_bytes(state[245..261].try_into().unwrap());
    let accrued_protocol = read_u64(state, 271);
    if read_key(state, 211) != SYS
        || state[243..245] != [0, 0]
        || state[269..271] != [0, 0]
        || state[287..].iter().any(|byte| *byte != 0)
        || state[279..287] != [0; 8]
        || virtual_quote != -i128::from(accrued_protocol)
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "PumpSwap fee, boost, or creator-account variant",
        ));
    }
    if [
        read_key(state, 43),
        read_key(state, 75),
        read_key(state, 139),
        read_key(state, 171),
    ] != [base_mint, quote_mint, base_vault, quote_vault]
    {
        return Err(SpeculationError::InvalidAccount(pool));
    }
    owned(base, base_mint, CLASSIC_TOKEN, 82, &[])?;
    owned(base, quote_mint, CLASSIC_TOKEN, 82, &[])?;
    let row = base
        .get(&GLOBAL)
        .ok_or(SpeculationError::MissingAccount(GLOBAL))?;
    if row.owner != PROGRAM
        || row.executable
        || row.data.len() < 907
        || !row.data.starts_with(&GLOBAL_DISC)
    {
        return Err(SpeculationError::InvalidAccount(GLOBAL));
    }
    let global = &row.data;
    let recipients = recipients(
        base,
        payer,
        quote_mint,
        tx,
        swap,
        (buying, version2),
        global,
    )?;
    let mut distinct = BTreeSet::from([
        pool,
        payer,
        user_base,
        user_quote,
        base_vault,
        quote_vault,
        recipients.buyback_ata,
    ]);
    if distinct.len() != 7
        || recipients
            .protocol
            .is_some_and(|(_, ata)| !distinct.insert(ata))
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "PumpSwap aliased token accounts",
        ));
    }
    let amount = read_u64(&swap.data, 8);
    let threshold = read_u64(&swap.data, 16);
    let (mint_in, variant) = match (buying, exact_out) {
        (true, true) => (quote_mint, SwapAmount::BaseOut),
        (true, false) => (quote_mint, SwapAmount::QuoteIn),
        (false, _) => (base_mint, SwapAmount::BaseIn),
    };
    let trade = pumpswap::speculative_swap_amounts(base, pool, mint_in, variant, amount)?;
    if (exact_out && trade.amount_in > threshold) || (!exact_out && trade.amount_out < threshold) {
        return Err(SpeculationError::Slippage);
    }
    if trade.creator != 0 {
        return Err(SpeculationError::UnsupportedInstruction(
            "PumpSwap creator fees",
        ));
    }

    let buyback_bps = read_u64(global, 899);
    if buyback_bps > 10_000 {
        return Err(SpeculationError::InvalidAccount(GLOBAL));
    }
    let buyback = (u128::from(trade.protocol) * u128::from(buyback_bps) / 10_000) as u64;
    let protocol = trade.protocol - buyback;
    let external = i128::from(if version2 { buyback } else { trade.protocol });
    let amount_in = i128::from(trade.amount_in);
    let amount_out = i128::from(trade.amount_out);
    let (user_base_delta, user_quote_delta) = if buying {
        (amount_out, -amount_in)
    } else {
        (-amount_in, amount_out)
    };
    let mut writes = BTreeMap::from([
        (
            user_base,
            project_token(base, user_base, base_mint, payer, user_base_delta)?,
        ),
        (
            user_quote,
            project_token(base, user_quote, quote_mint, payer, user_quote_delta)?,
        ),
        (
            base_vault,
            project_token(base, base_vault, base_mint, pool, -user_base_delta)?,
        ),
        (
            quote_vault,
            project_token(
                base,
                quote_vault,
                quote_mint,
                pool,
                -user_quote_delta - external,
            )?,
        ),
        (
            recipients.buyback_ata,
            project_token(
                base,
                recipients.buyback_ata,
                quote_mint,
                recipients.buyback,
                i128::from(buyback),
            )?,
        ),
    ]);
    if let Some((wallet, account)) = recipients.protocol {
        writes.insert(
            account,
            project_token(base, account, quote_mint, wallet, i128::from(protocol))?,
        );
    } else {
        let mut next = state.to_vec();
        let virtual_quote = virtual_quote
            .checked_sub(i128::from(protocol))
            .ok_or(SpeculationError::Arithmetic)?;
        next[245..261].copy_from_slice(&virtual_quote.to_le_bytes());
        let accrued_protocol = accrued_protocol
            .checked_add(protocol)
            .ok_or(SpeculationError::Arithmetic)?;
        next[271..279].copy_from_slice(&accrued_protocol.to_le_bytes());
        writes.insert(pool, with_data(pool_row, next, pool_row.lamports));
    }
    Ok(MarketEffect {
        pool,
        amount_in: trade.amount_in,
        amount_out: trade.amount_out,
        market_keys: vec![pool, base_vault, quote_vault],
        writes,
    })
}

struct Recipients {
    buyback: Pubkey,
    buyback_ata: Pubkey,
    protocol: Option<(Pubkey, Pubkey)>,
}

fn recipients(
    bank: &Bank,
    payer: Pubkey,
    quote_mint: Pubkey,
    tx: &ResolvedWatchedTx<'_>,
    swap: &CompiledInstruction,
    (buying, version2): (bool, bool),
    global: &[u8],
) -> Result<Recipients, SpeculationError> {
    let position = |role: usize| usize::from(swap.accounts[role]);
    let key = |role| tx.keys[position(role)];
    let is_writable = |role| writable(tx.message, position(role));
    static EVENT: OnceLock<Pubkey> = OnceLock::new();
    let event =
        *EVENT.get_or_init(|| Pubkey::find_program_address(&[b"__event_authority"], &PROGRAM).0);
    let valid_volume = |volume| {
        if volume != pump_volume_address(payer)
            || read_key(&owned(bank, volume, PROGRAM, 137, &USER_VOLUME)?.data, 8) != payer
        {
            return Err(SpeculationError::InvalidAccount(volume));
        }
        Ok(())
    };
    let listed = |offset: usize, wallet| {
        wallet != SYS && (0..8).any(|i| read_key(global, offset + i * 32) == wallet)
    };
    if version2 {
        if [key(9), key(10), key(11), key(13), key(15), key(16)]
            != [
                CLASSIC_TOKEN,
                CLASSIC_TOKEN,
                SYS,
                FEE_CONFIG,
                event,
                PROGRAM,
            ]
            || !is_writable(12)
            || !is_writable(14)
        {
            return Err(SpeculationError::UnsupportedInstruction(
                "PumpSwap v2 account roles",
            ));
        }
        valid_volume(key(12))?;
        let buyback_ata = key(14);
        let buyback = read_key(&owned(bank, buyback_ata, CLASSIC_TOKEN, 165, &[])?.data, 32);
        if !listed(643, buyback)
            || associated_token_address(buyback, quote_mint, CLASSIC_TOKEN) != buyback_ata
        {
            return Err(SpeculationError::InvalidAccount(buyback_ata));
        }
        return Ok(Recipients {
            buyback,
            buyback_ata,
            protocol: None,
        });
    }

    let fee_index = if buying { 21 } else { 19 };
    let protocol_wallet = key(9);
    let protocol_ata = key(10);
    let buyback = key(fee_index + 2);
    let buyback_ata = key(fee_index + 3);
    if [
        key(11),
        key(12),
        key(13),
        key(14),
        key(15),
        key(16),
        key(fee_index),
        key(fee_index + 1),
    ] != [
        CLASSIC_TOKEN,
        CLASSIC_TOKEN,
        SYS,
        ATA,
        event,
        PROGRAM,
        FEE_CONFIG,
        FEE_PROGRAM,
    ] || !is_writable(10)
        || !is_writable(fee_index + 3)
        || !listed(57, protocol_wallet)
        || !listed(643, buyback)
        || associated_token_address(protocol_wallet, quote_mint, CLASSIC_TOKEN) != protocol_ata
        || associated_token_address(buyback, quote_mint, CLASSIC_TOKEN) != buyback_ata
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "PumpSwap v1 account roles",
        ));
    }
    static CREATOR_AUTHORITY: OnceLock<Pubkey> = OnceLock::new();
    let authority = *CREATOR_AUTHORITY.get_or_init(|| {
        Pubkey::find_program_address(&[b"creator_vault", SYS.as_ref()], &PROGRAM).0
    });
    if key(18) != authority
        || key(17) != associated_token_address(authority, quote_mint, CLASSIC_TOKEN)
    {
        return Err(SpeculationError::InvalidAccount(key(17)));
    }
    project_token(bank, key(17), quote_mint, authority, 0)?;
    if buying {
        static GLOBAL_VOLUME_ADDRESS: OnceLock<Pubkey> = OnceLock::new();
        let address = *GLOBAL_VOLUME_ADDRESS.get_or_init(|| {
            Pubkey::find_program_address(&[b"global_volume_accumulator"], &PROGRAM).0
        });
        if key(19) != address {
            return Err(SpeculationError::InvalidAccount(key(19)));
        }
        owned(bank, address, PROGRAM, 600, &GLOBAL_VOLUME)?;
        valid_volume(key(20))?;
    }
    Ok(Recipients {
        buyback,
        buyback_ata,
        protocol: Some((protocol_wallet, protocol_ata)),
    })
}
