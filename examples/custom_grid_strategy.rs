//! Run offline with `cargo run --release --example custom_grid_strategy`.
//! In a custom client, assign `settings.input_policy = input_policy()` before
//! starting the engine. The distributed CLI keeps its default optimizer.
use solana_arb_rust::router::{
    fees::FeePolicy,
    optimizer::{InputPolicy, Optimizer},
};

#[path = "support/grid_bank.rs"]
mod grid_bank;

fn input_policy() -> InputPolicy {
    InputPolicy::fixed_grid(&[10_000_000, 25_000_000, 50_000_000, 100_000_000])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (bank, route) = grid_bank::two_pool_cycle();
    let optimizer = Optimizer {
        min_amount_in: 10_000_000,
        min_spot_edge_bps: 1,
        min_gross_profit_lamports: 45_000,
        max_gross_profit_lamports: None,
        transit_haircut_bps: 0,
        fees: FeePolicy {
            priority_micro_lamports: 20_000,
            min_net_profit_lamports: 5_000,
            tip_share_bps: 3_500,
            min_tip_lamports: 15_000,
            max_tip_lamports: 150_000,
        },
    };
    let available_wsol = 100_000_000;
    let max_trade_input_lamports = 50_000_000;
    let result = optimizer.evaluate_routes_with_cpi(
        &[route],
        &bank,
        available_wsol,
        true,
        input_policy(),
        max_trade_input_lamports,
    )?;
    let candidate = result
        .candidates
        .first()
        .ok_or("no eligible input in fixture")?;
    println!(
        "Synthetic bank, lamports: input={} output={} network_fee={} tip={} net={} final_min_out={}",
        candidate.quote.amount_in,
        candidate.quote.amount_out,
        candidate.economics.network_fee_lamports,
        candidate.economics.tip_lamports,
        candidate.economics.net_lamports,
        candidate.economics.final_min_out,
    );
    Ok(())
}
