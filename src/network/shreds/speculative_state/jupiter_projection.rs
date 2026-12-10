use super::{
    Bank, CLASSIC_TOKEN, CompiledInstruction, DexKind, Pubkey, ResolvedWatchedTx, SpeculationError,
    TOKEN_2022, canonical_ata, dex, jupiter, read_key, writable,
};

const EVENT_AUTHORITY: Pubkey =
    solana_pubkey::pubkey!("D8cy77BBepLMngZx6ZukaTff5hCt1HrWyKk3Hnd9oitf");
const SWAP: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];
const SWAP_V2: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];
const BPS: u128 = 10_000;

pub(super) struct JupiterLeg {
    pub dex: DexKind,
    pub instruction: CompiledInstruction,
    pub authority: u8,
    pub prefix_len: usize,
    pub minimum_out: u64,
}

struct Settlement {
    authority: u8,
    dex_source: u8,
    dex_destination: u8,
    mint_in: Option<Pubkey>,
    mint_out: Pubkey,
}

fn roles(
    tx: &ResolvedWatchedTx<'_>,
    prefix: &[u8],
    kind: jupiter::RouteKind,
) -> Result<Settlement, SpeculationError> {
    let bad_roles = SpeculationError::UnsupportedInstruction("Jupiter v6 account roles");
    let key = |index: u8| tx.keys[usize::from(index)];
    let signer = |index: u8| tx.message.is_signer(usize::from(index));
    let write = |index: u8| writable(tx.message, usize::from(index));
    let JupiterRoles {
        result,
        fee,
        event,
        program,
    } = match (kind, prefix) {
        (
            jupiter::RouteKind::Route,
            &[
                token,
                user,
                source,
                destination,
                optional_destination,
                mint_out,
                fee,
                event,
                program,
            ],
        ) if key(token) == CLASSIC_TOKEN
            && signer(user)
            && [source, destination].into_iter().all(write)
            && (optional_destination == destination
                || key(optional_destination) == jupiter::PROGRAM_ID) =>
        {
            JupiterRoles {
                result: Settlement {
                    authority: user,
                    dex_source: source,
                    dex_destination: destination,
                    mint_in: None,
                    mint_out: key(mint_out),
                },
                fee,
                event,
                program,
            }
        }
        (
            jupiter::RouteKind::SharedAccountsRoute { id },
            &[
                token,
                authority,
                user,
                source,
                program_source,
                program_destination,
                destination,
                mint_in,
                mint_out,
                fee,
                token_2022,
                event,
                program,
            ],
        ) if key(token) == CLASSIC_TOKEN
            && signer(user)
            && [source, program_source, program_destination, destination]
                .into_iter()
                .all(write)
            && [TOKEN_2022, jupiter::PROGRAM_ID].contains(&key(token_2022)) =>
        {
            let expected =
                Pubkey::try_find_program_address(&[b"authority", &[id]], &jupiter::PROGRAM_ID)
                    .map(|pair| pair.0)
                    .ok_or(bad_roles.clone())?;
            let program_atas = [
                canonical_ata(expected, key(mint_in), CLASSIC_TOKEN).ok(),
                canonical_ata(expected, key(mint_out), CLASSIC_TOKEN).ok(),
            ];
            let distinct_accounts = [source, program_source, program_destination, destination]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>();
            if expected != key(authority)
                || program_atas != [Some(key(program_source)), Some(key(program_destination))]
                || distinct_accounts.len() != 4
            {
                return Err(bad_roles);
            }
            JupiterRoles {
                result: Settlement {
                    authority,
                    dex_source: program_source,
                    dex_destination: program_destination,
                    mint_in: Some(key(mint_in)),
                    mint_out: key(mint_out),
                },
                fee,
                event,
                program,
            }
        }
        _ => return Err(bad_roles),
    };
    if key(event) != EVENT_AUTHORITY
        || key(program) != jupiter::PROGRAM_ID
        || key(fee) != jupiter::PROGRAM_ID
        || result.dex_source == result.dex_destination
    {
        return Err(bad_roles);
    }
    Ok(result)
}

struct JupiterRoles {
    result: Settlement,
    fee: u8,
    event: u8,
    program: u8,
}

/// Reconstruct only native instructions with one unambiguous exact-in hop.
/// The outer plan gives a topology and a total input, not a byte-for-byte
/// description of all possible adapter CPIs.
pub(super) fn direct_leg(
    base: &Bank,
    tx: &ResolvedWatchedTx<'_>,
    outer: &CompiledInstruction,
) -> Result<JupiterLeg, SpeculationError> {
    let route = jupiter::decode_route(&outer.data)?;
    let [step] = route.steps.as_slice() else {
        return Err(SpeculationError::UnsupportedInstruction(
            "Jupiter v6 multi-step route",
        ));
    };
    if (step.percent, step.input_index, step.output_index) != (100, 0, 1)
        || route.platform_fee_bps != 0
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "Jupiter v6 split or platform fee",
        ));
    }
    if route.in_amount == 0 || route.quoted_out_amount == 0 || u128::from(route.slippage_bps) > BPS
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "Jupiter v6 invalid exact-in thresholds",
        ));
    }
    let prefix_len = route.kind.fixed_accounts_len();
    let (prefix, rest) = outer.accounts.split_at_checked(prefix_len).ok_or(
        SpeculationError::UnsupportedInstruction("Jupiter v6 missing account prefix"),
    )?;
    let settlement = roles(tx, prefix, route.kind)?;
    let adapter = adapter(tx, step.swap.kind, rest)?;
    let minimum = u128::from(route.quoted_out_amount) * (BPS - u128::from(route.slippage_bps));
    // A conservative integral minimum for the outer route's slippage check.
    let minimum = minimum.div_ceil(BPS) as u64;
    let key = |index: u8| tx.keys[usize::from(index)];
    if (adapter.actor, adapter.source, adapter.destination)
        != (
            settlement.authority,
            settlement.dex_source,
            settlement.dex_destination,
        )
    {
        return Err(SpeculationError::UnsupportedInstruction(
            "Jupiter v6 adapter account roles",
        ));
    }
    let (mint_in, mint_out) = match step.swap.kind {
        jupiter::SwapKind::Whirlpool { a_to_b } => {
            let mints = dex::registered_mints(base, adapter.dex, key(adapter.accounts[2]))?;
            let side = usize::from(!a_to_b);
            (mints[side], mints[1 - side])
        }
        jupiter::SwapKind::WhirlpoolSwapV2 { a_to_b, .. } => {
            let mints = [5, 6].map(|role| key(adapter.accounts[role]));
            let side = usize::from(!a_to_b);
            (mints[side], mints[1 - side])
        }
        jupiter::SwapKind::RaydiumClmm => {
            let mint = |index| {
                let address = key(adapter.accounts[index]);
                let account = super::owned(base, address, CLASSIC_TOKEN, 165, &[])?;
                Ok::<_, SpeculationError>(read_key(&account.data, 0))
            };
            (mint(5)?, mint(6)?)
        }
        _ => return Err(unproven_adapter()),
    };
    if settlement.mint_out != mint_out || settlement.mint_in.is_some_and(|mint| mint != mint_in) {
        return Err(SpeculationError::UnsupportedInstruction(
            "Jupiter v6 mint path",
        ));
    }
    Ok(JupiterLeg {
        dex: adapter.dex,
        instruction: adapter.native_instruction(step.swap.kind, route.in_amount),
        authority: settlement.authority,
        prefix_len,
        minimum_out: minimum,
    })
}

struct Adapter<'a> {
    dex: DexKind,
    program: u8,
    accounts: &'a [u8],
    actor: u8,
    source: u8,
    destination: u8,
}

impl Adapter<'_> {
    fn native_instruction(&self, swap: jupiter::SwapKind<'_>, amount: u64) -> CompiledInstruction {
        // The modeled CPI variants use an unbounded price and leave the
        // slippage check to the Jupiter instruction.
        let mut data = Vec::with_capacity(43);
        if matches!(swap, jupiter::SwapKind::WhirlpoolSwapV2 { .. }) {
            data.extend_from_slice(&SWAP_V2);
        } else {
            data.extend_from_slice(&SWAP);
        }
        data.extend_from_slice(&amount.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes());
        data.extend_from_slice(&0u128.to_le_bytes());
        data.push(1);
        match swap {
            jupiter::SwapKind::Whirlpool { a_to_b } => data.push(u8::from(a_to_b)),
            jupiter::SwapKind::WhirlpoolSwapV2 { a_to_b, .. } => {
                data.extend_from_slice(&[u8::from(a_to_b), 0]);
            }
            _ => {}
        }
        CompiledInstruction {
            program_id_index: self.program,
            accounts: self.accounts.to_vec(),
            data,
        }
    }
}

fn unproven_adapter() -> SpeculationError {
    SpeculationError::UnsupportedInstruction("Jupiter v6 unproven adapter layout")
}

fn adapter<'a>(
    tx: &ResolvedWatchedTx<'_>,
    swap: jupiter::SwapKind<'_>,
    accounts: &'a [u8],
) -> Result<Adapter<'a>, SpeculationError> {
    let (&program, accounts) = accounts.split_first().ok_or_else(unproven_adapter)?;
    let key = |index: u8| tx.keys[usize::from(index)];
    let (dex, actor, source, destination, accounts) = match (swap, accounts) {
        (
            jupiter::SwapKind::Whirlpool { a_to_b },
            &[token, actor, _, user_a, _, user_b, _, _, _, _, _],
        ) if key(program) == dex::orca_whirlpool::PROGRAM_ID && key(token) == CLASSIC_TOKEN => {
            let (source, destination) = if a_to_b {
                (user_a, user_b)
            } else {
                (user_b, user_a)
            };
            (DexKind::OrcaWhirlpool, actor, source, destination, accounts)
        }
        (
            jupiter::SwapKind::WhirlpoolSwapV2 {
                a_to_b,
                remaining_accounts_info: None,
            },
            &[
                token_a,
                token_b,
                _,
                actor,
                _,
                _,
                _,
                user_a,
                _,
                user_b,
                _,
                _,
                _,
                _,
                _,
            ],
        ) if key(program) == dex::orca_whirlpool::PROGRAM_ID
            && [key(token_a), key(token_b)] == [CLASSIC_TOKEN; 2] =>
        {
            let (source, destination) = if a_to_b {
                (user_a, user_b)
            } else {
                (user_b, user_a)
            };
            (DexKind::OrcaWhirlpool, actor, source, destination, accounts)
        }
        (jupiter::SwapKind::RaydiumClmm, _) if key(program) == dex::raydium_clmm::PROGRAM_ID => {
            // Legacy Jupiter appends its own readonly program as an end marker.
            let (&end, native) = accounts.split_last().ok_or_else(unproven_adapter)?;
            let &[actor, _, _, source, destination, _, _, _, token, _, ..] = native else {
                return Err(unproven_adapter());
            };
            if key(end) != jupiter::PROGRAM_ID || key(token) != CLASSIC_TOKEN {
                return Err(unproven_adapter());
            }
            (DexKind::RaydiumClmm, actor, source, destination, native)
        }
        _ => return Err(unproven_adapter()),
    };
    Ok(Adapter {
        dex,
        program,
        accounts,
        actor,
        source,
        destination,
    })
}


