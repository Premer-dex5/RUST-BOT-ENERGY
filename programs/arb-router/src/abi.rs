use pinocchio::{error::ProgramError, Address};

pub const EXECUTE_ROUTE: u8 = 1;
pub const HEADER_SIZE: usize = 10;
pub const LEG_SIZE: usize = 8;
pub const MAX_LEGS: usize = 3;
pub const MAX_LEG_ACCOUNTS: usize = 32;
pub const MAX_SWAP_DATA: usize = 43;

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Dex {
    PumpSwap = 0,
    Orca = 1,
    RaydiumClmm = 2,
    RaydiumCpmm = 3,
    RaydiumAmmV4 = 4,
    MeteoraDlmm = 5,
}

impl TryFrom<u8> for Dex {
    type Error = ProgramError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::PumpSwap,
            1 => Self::Orca,
            2 => Self::RaydiumClmm,
            3 => Self::RaydiumCpmm,
            4 => Self::RaydiumAmmV4,
            5 => Self::MeteoraDlmm,
            _ => return Err(ProgramError::InvalidInstructionData),
        })
    }
}

pub struct SwapLayout {
    pub program: Address,
    pub authority: usize,
    pub source: usize,
    pub destination: usize,
    pub amount_offset: usize,
}

const SWAP_V2: [u8; 8] = [43, 4, 237, 11, 26, 201, 30, 98];

impl Dex {
    pub const fn program(self) -> Address {
        Address::from_str_const(match self {
            Self::PumpSwap => "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA",
            Self::Orca => "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc",
            Self::RaydiumClmm => "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK",
            Self::RaydiumCpmm => "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C",
            Self::RaydiumAmmV4 => "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
            Self::MeteoraDlmm => "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo",
        })
    }

    pub fn layout(self, data: &[u8], accounts: usize) -> Result<SwapLayout, ProgramError> {
        if accounts > MAX_LEG_ACCOUNTS {
            return Err(ProgramError::InvalidInstructionData);
        }
        // Account positions and opcodes match the exact-input builders. Reject
        // other variants and transfer-hook extras even for the same program ID.
        let (authority, source, destination, amount_offset) = match self {
            Self::PumpSwap if data.len() == 24 && accounts == 17 => match data[..8] {
                [93, 246, 130, 60, 231, 233, 64, 178] => (1, 5, 6, 8),
                [194, 171, 28, 70, 104, 77, 91, 47] => (1, 6, 5, 8),
                _ => return Err(ProgramError::InvalidInstructionData),
            },
            Self::Orca if accounts == 15 && data.len() == 43 && data.starts_with(&SWAP_V2) => {
                match data[40..43] {
                    [1, 1, 0] => (3, 7, 9, 8),
                    [1, 0, 0] => (3, 9, 7, 8),
                    _ => return Err(ProgramError::InvalidInstructionData),
                }
            }
            Self::RaydiumClmm
                if accounts >= 14
                    && data.len() == 41
                    && data.starts_with(&SWAP_V2)
                    && data[24..40] == [0; 16]
                    && data[40] == 1 =>
            {
                (0, 3, 4, 8)
            }
            Self::RaydiumCpmm
                if accounts == 13
                    && data.len() == 24
                    && data.starts_with(&[143, 190, 90, 218, 196, 30, 51, 222]) =>
            {
                (0, 4, 5, 8)
            }
            Self::RaydiumAmmV4 if accounts == 17 && data.len() == 17 && data[0] == 9 => {
                (16, 14, 15, 1)
            }
            Self::MeteoraDlmm
                if accounts >= 17
                    && data.len() == 28
                    && data.starts_with(&[65, 75, 63, 76, 235, 91, 91, 136])
                    && data[24..28] == [0; 4] =>
            {
                (10, 4, 5, 8)
            }
            _ => return Err(ProgramError::InvalidInstructionData),
        };
        Ok(SwapLayout {
            program: self.program(),
            authority,
            source,
            destination,
            amount_offset,
        })
    }
}
