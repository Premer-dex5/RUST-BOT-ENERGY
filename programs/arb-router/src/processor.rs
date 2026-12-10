use pinocchio::{
    cpi::invoke_with_bounds,
    error::ProgramError,
    instruction::{InstructionAccount, InstructionView},
    AccountView, Address, ProgramResult,
};

use crate::abi::{
    Dex, SwapLayout, EXECUTE_ROUTE, HEADER_SIZE, LEG_SIZE, MAX_LEG_ACCOUNTS, MAX_SWAP_DATA,
};

const TOKEN: Address = Address::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022: Address = Address::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const ATA: Address = Address::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const WSOL: Address = Address::from_str_const("So11111111111111111111111111111111111111112");
const SYSTEM: Address = Address::new_from_array([0; 32]);

pub const GAIN_BELOW_MINIMUM: u32 = 1;
pub const NONEMPTY_TRANSIT: u32 = 2;
pub const TRANSIT_NOT_CONSUMED: u32 = 3;
pub const NATIVE_BALANCE_DECREASED: u32 = 4;

struct Swap<'a> {
    data: &'a [u8],
    layout: SwapLayout,
    accounts: &'a [AccountView],
    writable: u32,
}

impl<'a> Swap<'a> {
    fn source(&self) -> &'a AccountView {
        &self.accounts[self.layout.source]
    }

    fn destination(&self) -> &'a AccountView {
        &self.accounts[self.layout.destination]
    }

    #[inline(never)]
    fn invoke(&self, amount: u64) -> ProgramResult {
        let mut bytes = [0; MAX_SWAP_DATA];
        let data = &mut bytes[..self.data.len()];
        data.copy_from_slice(self.data);
        let offset = self.layout.amount_offset;
        data[offset..offset + 8].copy_from_slice(&amount.to_le_bytes());

        let mut metas = [const { InstructionAccount::readonly(&SYSTEM) }; MAX_LEG_ACCOUNTS];
        let metas = &mut metas[..self.accounts.len()];
        for (index, (meta, account)) in metas.iter_mut().zip(self.accounts).enumerate() {
            *meta = InstructionAccount::new(
                account.address(),
                self.writable & (1 << index) != 0,
                index == self.layout.authority,
            );
        }
        invoke_with_bounds::<MAX_LEG_ACCOUNTS, _>(
            &InstructionView {
                program_id: &self.layout.program,
                data,
                accounts: metas,
            },
            self.accounts,
        )
    }
}

pub fn execute(_program: &Address, accounts: &mut [AccountView], data: &[u8]) -> ProgramResult {
    let [payer, wsol, rest @ ..] = &*accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !payer.is_signer() || !payer.owned_by(&SYSTEM) || payer.executable() || payer.data_len() != 0
    {
        return Err(ProgramError::MissingRequiredSignature);
    }
    let (header, payload) = data
        .split_at_checked(HEADER_SIZE)
        .ok_or(ProgramError::InvalidInstructionData)?;
    if header[0] != EXECUTE_ROUTE || !(2..=3).contains(&header[1]) {
        return Err(ProgramError::InvalidInstructionData);
    }
    let before = canonical_balance(wsol, payer.address(), true)?;
    let target = before
        .checked_add(read_amount(&header[2..])?)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    let native_before = payer.lamports();
    let count = usize::from(header[1]);
    let (descriptors, mut payload) = payload
        .split_at_checked(count * LEG_SIZE)
        .ok_or(ProgramError::InvalidInstructionData)?;
    let mut rest = rest;
    let mut source = wsol.address();
    let mut transit = None;
    let mut swaps = [const { None }; 3];
    for (index, (slot, leg)) in swaps
        .iter_mut()
        .zip(descriptors.chunks_exact(LEG_SIZE))
        .enumerate()
    {
        let (leg_accounts, remaining) = rest
            .split_at_checked(1 + usize::from(leg[2]))
            .ok_or(ProgramError::NotEnoughAccountKeys)?;
        let (leg_data, next_payload) = payload
            .split_at_checked(usize::from(leg[3]))
            .ok_or(ProgramError::InvalidInstructionData)?;
        let layout = Dex::try_from(leg[0])?.layout(leg_data, usize::from(leg[2]))?;
        let executable = &leg_accounts[0];
        let leg_accounts = &leg_accounts[1..];
        let writable = u32::from_le_bytes([leg[4], leg[5], leg[6], leg[7]]);
        if usize::from(leg[1]) != layout.amount_offset
            || !executable.executable()
            || executable.address() != &layout.program
            || writable.checked_shr(u32::from(leg[2])).unwrap_or(0) != 0
            || writable & (1 << layout.source) == 0
            || writable & (1 << layout.destination) == 0
            || leg_accounts[layout.authority].address() != payer.address()
            || leg_accounts
                .iter()
                .enumerate()
                .any(|(i, account)| writable & (1 << i) != 0 && !account.is_writable())
        {
            return Err(ProgramError::InvalidInstructionData);
        }
        let swap = Swap {
            data: leg_data,
            accounts: leg_accounts,
            layout,
            writable,
        };
        let destination = swap.destination();
        if swap.source().address() != source || destination.address() == source {
            return Err(ProgramError::InvalidArgument);
        }
        if index + 1 == count {
            if destination.address() != wsol.address() {
                return Err(ProgramError::InvalidArgument);
            }
        } else {
            if transit == Some(destination.address()) {
                return Err(ProgramError::InvalidArgument);
            }
            if canonical_balance(destination, payer.address(), false)? != 0 {
                return Err(ProgramError::Custom(NONEMPTY_TRANSIT));
            }
            transit = Some(destination.address());
        }
        source = destination.address();
        *slot = Some(swap);
        rest = remaining;
        payload = next_payload;
    }
    if !rest.is_empty() || !payload.is_empty() {
        return Err(ProgramError::InvalidInstructionData);
    }

    for (index, swap) in swaps[..count].iter().flatten().enumerate() {
        let amount = if index == 0 {
            let amount = read_amount(&swap.data[swap.layout.amount_offset..])?;
            if amount > before {
                return Err(ProgramError::InsufficientFunds);
            }
            amount
        } else {
            token_amount(swap.source())?
        };
        if amount == 0 {
            return Err(ProgramError::InsufficientFunds);
        }
        swap.invoke(amount)?;
        if index != 0 && token_amount(swap.source())? != 0 {
            return Err(ProgramError::Custom(TRANSIT_NOT_CONSUMED));
        }
    }

    if token_amount(wsol)? < target {
        return Err(ProgramError::Custom(GAIN_BELOW_MINIMUM));
    }
    if payer.lamports() < native_before {
        return Err(ProgramError::Custom(NATIVE_BALANCE_DECREASED));
    }
    Ok(())
}

fn read_amount(data: &[u8]) -> Result<u64, ProgramError> {
    let value = data
        .first_chunk::<8>()
        .ok_or(ProgramError::InvalidInstructionData)?;
    Ok(u64::from_le_bytes(*value))
}

fn token_amount(account: &AccountView) -> Result<u64, ProgramError> {
    let data = account.try_borrow()?;
    read_amount(data.get(64..72).ok_or(ProgramError::InvalidAccountData)?)
}

fn canonical_balance(
    account: &AccountView,
    payer: &Address,
    native: bool,
) -> Result<u64, ProgramError> {
    if !account.is_writable()
        || account.executable()
        || (!account.owned_by(&TOKEN) && !account.owned_by(&TOKEN_2022))
    {
        return Err(ProgramError::InvalidAccountOwner);
    }
    let data = account.try_borrow()?;
    if data.len() < 165 || data[32..64] != *payer.as_ref() || data[108] != 1 {
        return Err(ProgramError::InvalidAccountData);
    }
    let mint = &data[..32];
    if (mint == WSOL.as_ref()) != native
        || (native && (!account.owned_by(&TOKEN) || data[109..113] != [1, 0, 0, 0]))
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let program = if account.owned_by(&TOKEN) {
        &TOKEN
    } else {
        &TOKEN_2022
    };
    let expected =
        Address::try_find_program_address(&[payer.as_ref(), program.as_ref(), mint], &ATA)
            .ok_or(ProgramError::InvalidSeeds)?
            .0;
    if account.address() != &expected {
        return Err(ProgramError::InvalidSeeds);
    }
    read_amount(&data[64..72])
}
