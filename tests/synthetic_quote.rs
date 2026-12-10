use solana_arb_rust::{
    dex::raydium_cpmm::{AMM_V4_PROGRAM_ID, amm_v4_swap_quote},
    network::maintenance::CLASSIC_TOKEN,
    state::{Account, Bank, Pubkey},
};

const POOL: Pubkey = Pubkey::new_from_array([1; 32]);
const MINT_A: Pubkey = Pubkey::new_from_array([2; 32]);
const MINT_B: Pubkey = Pubkey::new_from_array([3; 32]);
const VAULT_A: Pubkey = Pubkey::new_from_array([4; 32]);
const VAULT_B: Pubkey = Pubkey::new_from_array([5; 32]);
const RESERVE_A: u64 = 1_000_000;
const RESERVE_B: u64 = 2_500_000;

fn mint(supply: u64) -> Account {
    let mut data = vec![0; 82];
    data[36..44].copy_from_slice(&supply.to_le_bytes());
    data[44] = 6; // SPL Mint decimals
    data[45] = 1; // initialized
    Account::new(CLASSIC_TOKEN, data, 1, false)
}

fn vault(mint: Pubkey, authority: Pubkey, amount: u64) -> Account {
    let mut data = vec![0; 165];
    data[..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(authority.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1; // SPL AccountState::Initialized
    Account::new(CLASSIC_TOKEN, data, 1, false)
}

fn synthetic_bank() -> Bank {
    let (authority, bump) = Pubkey::find_program_address(&[b"amm authority"], &AMM_V4_PROGRAM_ID);
    // Raydium AMM v4 pool layout: SwapOnly, classic SPL mints, 25/10_000 fee.
    let mut data = vec![0; 752];
    let fields = [
        (0, 6),
        (8, u64::from(bump)),
        (32, 6),
        (40, 6),
        (176, 25),
        (184, 10_000),
    ];
    for (offset, value) in fields {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    let addresses = [(336, VAULT_A), (368, VAULT_B), (400, MINT_A), (432, MINT_B)];
    for (offset, address) in addresses {
        data[offset..offset + 32].copy_from_slice(address.as_ref());
    }
    Bank::new(
        1,
        [
            (POOL, Account::new(AMM_V4_PROGRAM_ID, data, 1, false)),
            (MINT_A, mint(RESERVE_A)),
            (MINT_B, mint(RESERVE_B)),
            (VAULT_A, vault(MINT_A, authority, RESERVE_A)),
            (VAULT_B, vault(MINT_B, authority, RESERVE_B)),
        ],
    )
}

fn amount_out(bank: &Bank, mint_in: Pubkey, input: u64) -> u64 {
    // Same exact-input, eight-account SwapOnly quote used by the AMM v4 projection.
    amm_v4_swap_quote(bank, POOL, mint_in, input, false, false)
        .expect("synthetic SwapOnly exact-input quote")
        .amount_out
}

#[test]
fn fee_and_integer_output_preserve_the_constant_product_in_both_directions() {
    let bank = synthetic_bank();
    // 40_001 * 25/10_000 rounds up to 101 input units paid as the swap fee.
    let input = 40_001;
    let effective_input = input - 101;
    for (mint, reserve_in, reserve_out) in [
        (MINT_A, RESERVE_A, RESERVE_B),
        (MINT_B, RESERVE_B, RESERVE_A),
    ] {
        let out = amount_out(&bank, mint, input);
        assert!(out > 0 && out < reserve_out);
        let k = u128::from(reserve_in) * u128::from(reserve_out);
        let x_after = u128::from(reserve_in + effective_input);
        let y_after = u128::from(reserve_out - out);
        // The returned integer output preserves k; one unit more would violate it.
        assert!(x_after * y_after >= k);
        assert!(x_after * (y_after - 1) < k);
    }
}

#[test]
fn doubling_input_increases_output_with_price_impact() {
    let bank = synthetic_bank();
    let small = amount_out(&bank, MINT_A, 40_000);
    let large = amount_out(&bank, MINT_A, 80_000);
    assert!(large > small);
    assert!(large < 2 * small);
}
