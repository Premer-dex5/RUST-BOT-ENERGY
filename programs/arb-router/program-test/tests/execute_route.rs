//! Executes the compiled router in ProgramTest with a local, controlled venue processor.

use solana_account::Account;
use solana_keypair::Keypair;
use solana_program::{
    account_info::AccountInfo,
    entrypoint::ProgramResult,
    instruction::{AccountMeta, Instruction, InstructionError},
    program::{invoke, invoke_signed},
    program_error::ProgramError,
    program_option::COption,
    program_pack::Pack,
    pubkey::{Pubkey, pubkey},
};
use solana_program_test::{ProgramTest, processor};
use solana_rent::Rent;
use solana_signer::Signer;
use solana_transaction::{Transaction, TransactionError};
use spl_token_2022_interface::state::{Account as TokenAccount, AccountState};

const ROUTER: Pubkey = Pubkey::new_from_array([41; 32]);
const CPMM: Pubkey = pubkey!("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C");
const TOKEN: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const ATA: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const WSOL: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
const SWAP: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
const VAULT_AUTHORITY: &[u8] = b"vault_and_lp_mint_auth_seed";
const INPUT: u64 = 1_000;
const INITIAL_WSOL: u64 = 2_000;
const OUTPUT: u64 = 1_130;
const GAIN: u64 = OUTPUT - INPUT;

#[derive(Clone, Copy)]
struct Mint {
    address: Pubkey,
    token_program: Pubkey,
}

impl Mint {
    fn ata(self, authority: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[
                authority.as_ref(),
                self.token_program.as_ref(),
                self.address.as_ref(),
            ],
            &ATA,
        )
        .0
    }

    fn token_account(self, authority: Pubkey, amount: u64) -> Account {
        let rent = Rent::default().minimum_balance(TokenAccount::LEN);
        let is_native = self.address == WSOL;
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount::pack(
            TokenAccount {
                mint: self.address,
                owner: authority,
                amount,
                delegate: COption::None,
                state: AccountState::Initialized,
                is_native: if is_native {
                    COption::Some(rent)
                } else {
                    COption::None
                },
                delegated_amount: 0,
                close_authority: COption::None,
            },
            &mut data,
        )
        .unwrap();
        Account {
            lamports: rent + if is_native { amount } else { 0 },
            data,
            owner: self.token_program,
            executable: false,
            rent_epoch: 0,
        }
    }
}

fn transfer(
    source: &AccountInfo<'_>,
    destination: &AccountInfo<'_>,
    authority: &AccountInfo<'_>,
    token_program: &AccountInfo<'_>,
    amount: u64,
) -> Instruction {
    let mut data = vec![3]; // SPL Token / Token-2022 Transfer ABI
    data.extend_from_slice(&amount.to_le_bytes());
    Instruction {
        program_id: *token_program.key,
        accounts: vec![
            AccountMeta::new(*source.key, false),
            AccountMeta::new(*destination.key, false),
            AccountMeta::new_readonly(*authority.key, true),
        ],
        data,
    }
}

// Controlled venue under the Raydium CPMM ID in the test bank only. Its output
// is taken from the fixture, while real token programs enforce the input debit.
fn controlled_swap(
    program_id: &Pubkey,
    accounts: &[AccountInfo<'_>],
    data: &[u8],
) -> ProgramResult {
    let [
        payer,
        authority,
        _,
        _,
        source,
        destination,
        input_vault,
        output_vault,
        input_token,
        output_token,
        _,
        _,
        observation,
    ] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if data.len() != 24 || !data.starts_with(&SWAP) {
        return Err(ProgramError::InvalidInstructionData);
    }
    let amount = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let min_out = u64::from_le_bytes(data[16..24].try_into().unwrap());
    let expected_amount;
    let output;
    {
        let observation = observation.try_borrow_data()?;
        expected_amount = u64::from_le_bytes(observation[..8].try_into().unwrap());
        output = u64::from_le_bytes(observation[8..16].try_into().unwrap());
    }
    if min_out > output || amount != expected_amount {
        return Err(ProgramError::InvalidArgument);
    }
    invoke(
        &transfer(source, input_vault, payer, input_token, amount),
        &[
            source.clone(),
            input_vault.clone(),
            payer.clone(),
            input_token.clone(),
        ],
    )?;
    let (expected, bump) = Pubkey::find_program_address(&[VAULT_AUTHORITY], program_id);
    if authority.key != &expected {
        return Err(ProgramError::InvalidSeeds);
    }
    invoke_signed(
        &transfer(output_vault, destination, authority, output_token, output),
        &[
            output_vault.clone(),
            destination.clone(),
            authority.clone(),
            output_token.clone(),
        ],
        &[&[VAULT_AUTHORITY, &[bump]]],
    )
}

fn system_account() -> Account {
    Account {
        lamports: 10_000_000,
        ..Account::default()
    }
}

fn placeholder(test: &mut ProgramTest, address: Pubkey) {
    test.add_account(address, system_account());
}

fn setup_leg(
    test: &mut ProgramTest,
    payer: Pubkey,
    authority: Pubkey,
    input: Mint,
    output: Mint,
    expected_amount: u64,
    observed_credit: u64,
) -> Vec<AccountMeta> {
    let input_vault = Pubkey::new_unique();
    let output_vault = Pubkey::new_unique();
    test.add_account(input_vault, input.token_account(authority, 20_000));
    test.add_account(output_vault, output.token_account(authority, 20_000));
    let config = Pubkey::new_unique();
    let pool = Pubkey::new_unique();
    placeholder(test, config);
    placeholder(test, pool);
    let observation = Pubkey::new_unique();
    let mut data = expected_amount.to_le_bytes().to_vec();
    data.extend_from_slice(&observed_credit.to_le_bytes());
    test.add_account(
        observation,
        Account {
            owner: CPMM,
            data,
            ..system_account()
        },
    );
    vec![
        AccountMeta::new_readonly(payer, true),
        AccountMeta::new_readonly(authority, false),
        AccountMeta::new_readonly(config, false),
        AccountMeta::new(pool, false),
        AccountMeta::new(input.ata(&payer), false),
        AccountMeta::new(output.ata(&payer), false),
        AccountMeta::new(input_vault, false),
        AccountMeta::new(output_vault, false),
        AccountMeta::new_readonly(input.token_program, false),
        AccountMeta::new_readonly(output.token_program, false),
        AccountMeta::new_readonly(input.address, false),
        AccountMeta::new_readonly(output.address, false),
        AccountMeta::new(observation, false),
    ]
}

async fn run(legs: usize, floor: u64, opening_transit: u64, rejection: Option<u32>) {
    let mut test = ProgramTest::default();
    test.prefer_bpf(true);
    // Missing SBF is a hard failure. A native router would miss CPI ABI issues.
    test.add_program("arb_router", ROUTER, None);
    test.prefer_bpf(false);
    test.add_program("controlled_cpmm", CPMM, processor!(controlled_swap));
    let payer = &Keypair::new();
    test.add_account(payer.pubkey(), system_account());
    let authority = Pubkey::find_program_address(&[VAULT_AUTHORITY], &CPMM).0;
    placeholder(&mut test, authority);
    let token = Mint {
        address: Pubkey::new_unique(),
        token_program: TOKEN,
    };
    let token_2022 = Mint {
        address: Pubkey::new_unique(),
        token_program: TOKEN_2022,
    };
    let wsol = Mint {
        address: WSOL,
        token_program: TOKEN,
    };
    let mut tokens = vec![wsol, token];
    if legs == 3 {
        tokens.push(token_2022);
    }
    for (index, mint) in tokens.iter().copied().enumerate() {
        placeholder(&mut test, mint.address);
        let balance = match index {
            0 => INITIAL_WSOL,
            1 => opening_transit,
            _ => 0,
        };
        test.add_account(
            mint.ata(&payer.pubkey()),
            mint.token_account(payer.pubkey(), balance),
        );
    }
    tokens.push(wsol);
    let mut data = vec![1, legs as u8];
    data.extend_from_slice(&floor.to_le_bytes());
    let mut accounts = vec![
        AccountMeta::new_readonly(payer.pubkey(), true),
        AccountMeta::new(wsol.ata(&payer.pubkey()), false),
    ];
    let mut arguments = vec![];
    let mut expected = INPUT;
    for (index, mints) in tokens.windows(2).enumerate() {
        let credit = if index + 1 == legs {
            OUTPUT
        } else {
            940 + index as u64 * 30
        };
        let metas = setup_leg(
            &mut test,
            payer.pubkey(),
            authority,
            mints[0],
            mints[1],
            expected,
            credit,
        );
        let mask: u32 = metas.iter().enumerate().fold(0, |mask, (index, meta)| {
            mask | (u32::from(meta.is_writable) << index)
        });
        data.extend_from_slice(&[3, 8, metas.len() as u8, 24]);
        data.extend_from_slice(&mask.to_le_bytes());
        arguments.extend_from_slice(&SWAP);
        let quoted = if index == 0 { INPUT } else { 1_200 };
        arguments.extend_from_slice(&quoted.to_le_bytes());
        arguments.extend_from_slice(&1u64.to_le_bytes());
        accounts.push(AccountMeta::new_readonly(CPMM, false));
        accounts.extend(metas);
        expected = credit;
    }
    data.extend_from_slice(&arguments);

    let (client, fee_payer, blockhash) = test.start().await;
    let tx = Transaction::new_signed_with_payer(
        &[Instruction {
            program_id: ROUTER,
            accounts,
            data,
        }],
        Some(&fee_payer.pubkey()),
        &[&fee_payer, payer],
        blockhash,
    );
    let result = client.process_transaction_with_metadata(tx).await.unwrap();
    if let Some(code) = rejection {
        assert_eq!(
            result.result,
            Err(TransactionError::InstructionError(
                0,
                InstructionError::Custom(code)
            )),
        );
    } else {
        assert_eq!(result.result, Ok(()));
    }
    let metadata = result.metadata.unwrap();
    assert!(metadata.compute_units_consumed > 0);
    println!(
        "legs={legs} router_result={:?} controlled_cu={}",
        result.result, metadata.compute_units_consumed
    );
    for (index, mint) in tokens[..legs].iter().enumerate() {
        let address = mint.ata(&payer.pubkey());
        let account = client.get_account(address).await.unwrap().unwrap();
        let amount = TokenAccount::unpack(&account.data).unwrap().amount;
        let expected = match index {
            0 if rejection.is_some() => INITIAL_WSOL,
            0 => INITIAL_WSOL + GAIN,
            1 => opening_transit,
            _ => 0,
        };
        assert_eq!(amount, expected);
        if index == 0 {
            assert_eq!(
                account.lamports,
                Rent::default().minimum_balance(TokenAccount::LEN) + expected
            );
        }
    }
}

#[tokio::test]
async fn two_legs_spend_the_actual_underfilled_credit() {
    run(2, GAIN, 0, None).await;
}

#[tokio::test]
async fn three_legs_spend_both_actual_credits_including_token_2022() {
    run(3, GAIN, 0, None).await;
}

#[tokio::test]
async fn gain_one_lamport_below_floor_rolls_back_both_swaps() {
    run(2, GAIN + 1, 0, Some(1)).await;
}

#[tokio::test]
async fn preexisting_transit_funds_are_rejected() {
    run(2, GAIN, 1, Some(2)).await;
}
