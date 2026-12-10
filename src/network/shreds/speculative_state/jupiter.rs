//! Jupiter v6 exact-in instruction data. Adapter account roles and price bounds
//! are independent of these Borsh fields.
//!
//! Swap layouts are pinned to Jupiter-owned Anchor IDL C88XWfp26heEmDkmfSzeXP7Fd7GQJ2j9dDTUsyiZbUTa
//! at finalized slot 478386343, decompressed SHA-256
//! a71ee19aaf9b32893e9f297d2dcd25fc6cb04dad888a783714088471126de988.

use super::SpeculationError;
use crate::state::Pubkey;
use solana_pubkey::pubkey;

pub(super) const PROGRAM_ID: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");
const ROUTE: [u8; 8] = [229, 23, 203, 151, 122, 227, 173, 42];
const SHARED_ACCOUNTS_ROUTE: [u8; 8] = [193, 32, 155, 51, 65, 214, 156, 129];
const LAST_SWAP_TAG: u8 = 220;
const MAX_INSTRUCTION_DATA: usize = 4_096;
const MAX_VECTOR_ITEMS: usize = 256;
const ROUTE_TAIL_BYTES: usize = 19;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RouteKind {
    Route,
    SharedAccountsRoute { id: u8 },
}

impl RouteKind {
    pub(super) const fn fixed_accounts_len(self) -> usize {
        match self {
            Self::Route => 9,
            Self::SharedAccountsRoute { .. } => 13,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct DecodedRoute<'a> {
    pub steps: Vec<RouteStep<'a>>,
    pub kind: RouteKind,
    pub in_amount: u64,
    pub quoted_out_amount: u64,
    pub slippage_bps: u16,
    pub platform_fee_bps: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RouteStep<'a> {
    pub swap: Swap<'a>,
    pub percent: u8,
    pub input_index: u8,
    pub output_index: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Swap<'a> {
    pub discriminant: u8,
    pub kind: SwapKind<'a>,
    /// Validated Borsh fields of this variant, without the enum tag.
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SwapKind<'a> {
    Whirlpool {
        a_to_b: bool,
    },
    WhirlpoolSwapV2 {
        a_to_b: bool,
        remaining_accounts_info: Option<RemainingAccountsInfo<'a>>,
    },
    Raydium,
    RaydiumClmm,
    RaydiumClmmV2,
    RaydiumCp,
    MeteoraDlmm,
    MeteoraDlmmSwapV2 {
        remaining_accounts_info: RemainingAccountsInfo<'a>,
    },
    MeteoraDlmmPro {
        remaining_accounts_info: RemainingAccountsInfo<'a>,
    },
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RemainingAccountsInfo<'a> {
    /// Each pair contains the account type byte and its slice length.
    pub slices: &'a [[u8; 2]],
}

pub(super) fn decode_route(data: &[u8]) -> Result<DecodedRoute<'_>, SpeculationError> {
    if data.len() > MAX_INSTRUCTION_DATA {
        return Err(SpeculationError::MalformedMessage);
    }
    let mut body = Cursor(data);
    let kind = match body.read::<8>()? {
        ROUTE => RouteKind::Route,
        SHARED_ACCOUNTS_ROUTE => RouteKind::SharedAccountsRoute { id: body.byte()? },
        _ => {
            return Err(SpeculationError::UnsupportedInstruction(
                "Jupiter v6 exact-in route discriminator",
            ));
        }
    };
    let tail_at = body
        .0
        .len()
        .checked_sub(ROUTE_TAIL_BYTES)
        .ok_or(SpeculationError::MalformedMessage)?;
    let (steps, tail) = body.0.split_at(tail_at);
    let mut body = Cursor(steps);
    let count = body.count(4)?;
    let mut steps = Vec::with_capacity(count);
    for _ in 0..count {
        let swap = read_swap(&mut body)?;
        let [percent, input_index, output_index] = body.read()?;
        steps.push(RouteStep {
            swap,
            percent,
            input_index,
            output_index,
        });
    }
    if !body.0.is_empty() {
        return Err(SpeculationError::MalformedMessage);
    }
    let mut tail = Cursor(tail);
    Ok(DecodedRoute {
        steps,
        kind,
        in_amount: u64::from_le_bytes(tail.read()?),
        quoted_out_amount: u64::from_le_bytes(tail.read()?),
        slippage_bps: u16::from_le_bytes(tail.read()?),
        platform_fee_bps: tail.byte()?,
    })
}

fn read_swap<'a>(cursor: &mut Cursor<'a>) -> Result<Swap<'a>, SpeculationError> {
    let discriminant = cursor.byte()?;
    let payload_start = cursor.0;
    let kind = match discriminant {
        7 => SwapKind::Raydium,
        17 => SwapKind::Whirlpool {
            a_to_b: cursor.boolean()?,
        },
        26 => SwapKind::RaydiumClmm,
        38 => SwapKind::MeteoraDlmm,
        40 => SwapKind::RaydiumClmmV2,
        46 => SwapKind::RaydiumCp,
        47 => SwapKind::WhirlpoolSwapV2 {
            a_to_b: cursor.boolean()?,
            remaining_accounts_info: cursor.option(Cursor::remaining_accounts)?,
        },
        75 => SwapKind::MeteoraDlmmSwapV2 {
            remaining_accounts_info: cursor.remaining_accounts()?,
        },
        210 => SwapKind::MeteoraDlmmPro {
            remaining_accounts_info: cursor.remaining_accounts()?,
        },
        discriminant => {
            read_other_swap(cursor, discriminant)?;
            SwapKind::Other
        }
    };
    Ok(Swap {
        discriminant,
        kind,
        payload: &payload_start[..payload_start.len() - cursor.0.len()],
    })
}

fn read_other_swap(cursor: &mut Cursor<'_>, tag: u8) -> Result<(), SpeculationError> {
    match tag {
        // Single bool, Side, BisonFiPredictSide, or PerenaTrancheKind tag.
        8 | 12 | 15 | 16 | 18 | 21 | 23 | 24 | 27 | 28 | 39 | 58 | 60 | 61 | 64 | 85 | 89 | 94
        | 95 | 104 | 106 | 107 | 110 | 116 | 117 | 119 | 121 | 125 | 127 | 129 | 136 | 141
        | 145 | 151 | 152 | 153 | 160 | 162 | 164 | 165 | 166 | 168 | 174 | 177 | 178 | 181
        | 182 | 184 | 189 | 192 | 193 | 194 | 196 | 197 | 199 | 203 | 204 | 205 | 206 | 208
        | 209 | 213 | 215 => {
            cursor.tag(2)?;
        }
        29 | 122 | 207 => {
            cursor.take(16)?;
        }
        33 | 41 => {
            cursor.take(4)?;
        }
        42 => {
            cursor.byte()?;
            cursor.boolean()?;
            cursor.boolean()?;
        }
        43 | 135 => {
            cursor.take(10)?;
        }
        44 | 45 => {
            cursor.take(5)?;
        }
        71 => {
            cursor.take(2)?;
        }
        81 | 82 | 159 => {
            cursor.take(8)?;
        }
        86 => {
            cursor.boolean()?;
            cursor.byte()?;
        }
        87 | 118 | 157 => {
            cursor.take(8)?;
            cursor.boolean()?;
        }
        103 => {
            cursor.boolean()?;
            cursor.option(Cursor::remaining_accounts)?;
        }
        111 => {
            for _ in 0..cursor.count(1)? {
                read_candidate_swap(cursor)?;
            }
            cursor.option(Cursor::byte)?;
        }
        120 => {
            cursor.tag(2)?;
            let len = cursor.length()?;
            cursor.take(len)?;
        }
        123 => {
            cursor.take(48)?;
        }
        126 => {
            cursor.tag(2)?;
            cursor.take(16)?;
        }
        132 | 172 => {
            cursor.tag(8)?;
        }
        146 => {
            for _ in 0..cursor.count(5)? {
                read_candidate_swap(cursor)?;
                cursor.take(4)?;
            }
            cursor.take(2)?;
        }
        155 | 167 | 187 | 191 => {
            cursor.tag(2)?;
            cursor.boolean()?;
        }
        161 => {
            cursor.tag(2)?;
            cursor.take(4)?;
        }
        170 => {
            cursor.byte()?;
        }
        171 => {
            cursor.tag(3)?;
        }
        183 => {
            cursor.tag(2)?;
            cursor.option(Cursor::byte)?;
        }
        185..=186 | 190 => {
            cursor.take(match tag {
                185 => 56,
                186 => 64,
                _ => 80,
            })?;
            cursor.boolean()?;
        }
        // The remaining variants in this append-only IDL are unit variants.
        0..=LAST_SWAP_TAG => {}
        _ => {
            return Err(SpeculationError::UnsupportedInstruction(
                "Jupiter v6 Swap discriminant",
            ));
        }
    }
    Ok(())
}

fn read_candidate_swap(cursor: &mut Cursor<'_>) -> Result<(), SpeculationError> {
    let tag = cursor.tag(23)?;
    match tag {
        0 | 2 => {
            cursor.take(8)?;
            cursor.boolean()?;
        }
        1 | 5 | 7..=9 | 12 | 14 | 19..=22 => {
            cursor.tag(2)?;
        }
        10 => {
            cursor.boolean()?;
            cursor.option(Cursor::remaining_accounts)?;
        }
        15..=17 => {
            cursor.take(match tag {
                15 => 56,
                16 => 64,
                _ => 80,
            })?;
            cursor.boolean()?;
        }
        // Pinned unit CandidateSwap variants.
        _ => {}
    }
    Ok(())
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], SpeculationError> {
        let (bytes, rest) = self
            .0
            .split_at_checked(len)
            .ok_or(SpeculationError::MalformedMessage)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N], SpeculationError> {
        Ok(self.take(N)?.try_into().unwrap())
    }

    fn byte(&mut self) -> Result<u8, SpeculationError> {
        let [value] = self.read()?;
        Ok(value)
    }

    fn tag(&mut self, variants: u8) -> Result<u8, SpeculationError> {
        let tag = self.byte()?;
        if tag >= variants {
            return Err(SpeculationError::MalformedMessage);
        }
        Ok(tag)
    }

    fn boolean(&mut self) -> Result<bool, SpeculationError> {
        Ok(self.tag(2)? != 0)
    }

    fn length(&mut self) -> Result<usize, SpeculationError> {
        Ok(u32::from_le_bytes(self.read()?) as usize)
    }

    fn count(&mut self, min_width: usize) -> Result<usize, SpeculationError> {
        let count = self.length()?;
        if count > MAX_VECTOR_ITEMS || count > self.0.len() / min_width {
            return Err(SpeculationError::MalformedMessage);
        }
        Ok(count)
    }

    fn option<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, SpeculationError>,
    ) -> Result<Option<T>, SpeculationError> {
        self.boolean()?.then(|| read(self)).transpose()
    }

    fn remaining_accounts(&mut self) -> Result<RemainingAccountsInfo<'a>, SpeculationError> {
        let count = self.count(2)?;
        let (slices, _) = self.take(count * 2)?.as_chunks();
        Ok(RemainingAccountsInfo { slices })
    }
}


