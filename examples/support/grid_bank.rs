//! Two synthetic Raydium AMM v4 pools for the offline example.
use solana_arb_rust::{
    dex::{DexKind, raydium_cpmm::AMM_V4_PROGRAM_ID},
    network::maintenance::CLASSIC_TOKEN,
    router::graph::{Leg, Route, WSOL},
    state::{Account, Bank, Pubkey},
};

fn key(tag: u8) -> Pubkey {
    Pubkey::new_from_array([tag; 32])
}

pub fn two_pool_cycle() -> (Bank, Route) {
    let token = key(1);
    let dex = DexKind::RaydiumAmmV4;
    let (authority, bump) = Pubkey::find_program_address(&[b"amm authority"], &AMM_V4_PROGRAM_ID);
    let mut rows = Vec::new();
    for mint in [WSOL, token] {
        let mut data = vec![0; 82];
        data[36..44].copy_from_slice(&100_000_000_000u64.to_le_bytes());
        data[44] = 9;
        data[45] = 1;
        rows.push((mint, Account::new(CLASSIC_TOKEN, data, 1, false)));
    }
    for (tag, token_reserve) in [(10, 20_000_000_000u64), (20, 18_000_000_000u64)] {
        let mut pool = vec![0; 752];
        for (offset, value) in [
            (0, 6),
            (8, u64::from(bump)),
            (32, 9),
            (40, 9),
            (176, 25),
            (184, 10_000),
        ] {
            pool[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        let market = key(tag + 4);
        let order_program = key(99);
        for (offset, address) in [
            (336, key(tag + 1)),
            (368, key(tag + 2)),
            (400, WSOL),
            (432, token),
            (496, key(tag + 3)),
            (528, market),
            (560, order_program),
        ] {
            pool[offset..offset + 32].copy_from_slice(address.as_ref());
        }
        rows.push((key(tag), Account::new(AMM_V4_PROGRAM_ID, pool, 1, false)));
        for (address, mint, amount) in [
            (key(tag + 1), WSOL, 10_000_000_000),
            (key(tag + 2), token, token_reserve),
        ] {
            let mut vault = vec![0; 165];
            vault[..32].copy_from_slice(mint.as_ref());
            vault[32..64].copy_from_slice(authority.as_ref());
            vault[64..72].copy_from_slice(&amount.to_le_bytes());
            vault[108] = 1;
            rows.push((address, Account::new(CLASSIC_TOKEN, vault, 1, false)));
        }
        let mut orders = vec![0; 3228];
        orders[..5].copy_from_slice(b"serum");
        orders[5..13].copy_from_slice(&5u64.to_le_bytes());
        orders[13..45].copy_from_slice(market.as_ref());
        orders[45..77].copy_from_slice(authority.as_ref());
        orders[3221..].copy_from_slice(b"padding");
        rows.push((key(tag + 3), Account::new(order_program, orders, 1, false)));
    }
    let route = Route::Two([
        Leg {
            pool: key(10),
            dex,
            mint_in: WSOL,
            mint_out: token,
        },
        Leg {
            pool: key(20),
            dex,
            mint_in: token,
            mint_out: WSOL,
        },
    ]);
    (Bank::new(1, rows), route)
}
