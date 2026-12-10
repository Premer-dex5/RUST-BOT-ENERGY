//! Prices a bounded set of public pools using only the supplied bank.
//! stdin is one getMultipleAccounts result with its original, ordered keys.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use solana_arb_rust::{
    dex::{self, QuoteError},
    network::{
        indexer::{CLOCK, PoolPlan, pool_fee_bps, pool_plan},
        rpc::ACCOUNT_BATCH_LIMIT,
    },
    router::{
        graph::{PoolEntry, Route, RouteGraph, WSOL},
        optimizer::quote_route,
    },
    state::{Account, Bank, Pubkey},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    io,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Limit the public demonstration to these two WSOL/USDC markets and the
// WSOL/RAY and RAY/USDC markets. The snapshot can still request dependent rows.
const DEMO_POOLS: [&str; 4] = [
    "2AXXcN6oN9bBT5owwmTH53C7QHUXvhLeu718Kqt8rvY2",
    "7DFVkReyQT52W1ocZ6Xuva1QSqa6KeGuk9boGALi9C4H",
    "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE",
    "3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv",
];

#[derive(Deserialize, Serialize)]
struct CostModel {
    amount_in_lamports: u64,
    base_fee_lamports: u64,
    priority_fee_lamports: u64,
    tip_lamports: u64,
    min_net_lamports: u64,
}

impl CostModel {
    fn fees(&self) -> Result<u64> {
        self.base_fee_lamports
            .checked_add(self.priority_fee_lamports)
            .and_then(|sum| sum.checked_add(self.tip_lamports))
            .ok_or_else(|| "expense model exceeds u64".into())
    }
}

#[derive(Deserialize)]
struct Snapshot {
    pools: Vec<String>,
    keys: Vec<String>,
    bank: RpcBank,
    #[serde(flatten)]
    model: CostModel,
}

#[derive(Deserialize)]
struct RpcBank {
    context: Context,
    value: Vec<Option<Row>>,
}

#[derive(Deserialize)]
struct Context {
    slot: u64,
}

#[derive(Deserialize)]
struct Row {
    owner: String,
    lamports: u64,
    executable: bool,
    data: (String, String),
}

fn unique_keys(strings: &[String]) -> Result<Vec<Pubkey>> {
    let keys: Vec<Pubkey> = strings
        .iter()
        .map(|s| s.parse())
        .collect::<std::result::Result<_, _>>()?;
    if keys.is_empty()
        || keys.len() > ACCOUNT_BATCH_LIMIT
        || keys.iter().collect::<BTreeSet<_>>().len() != keys.len()
    {
        return Err("getMultipleAccounts needs 1..100 unique addresses".into());
    }
    Ok(keys)
}

fn decode_bank(keys: &[Pubkey], data: RpcBank) -> Result<Bank> {
    if keys.len() != data.value.len() {
        return Err("getMultipleAccounts row/key count mismatch".into());
    }
    let mut accounts = Vec::new();
    for (key, row) in keys.iter().copied().zip(data.value) {
        let Some(row) = row else { continue };
        if row.data.1 != "base64" {
            return Err("getMultipleAccounts response must use base64".into());
        }
        let account = Account::new(
            row.owner.parse()?,
            STANDARD.decode(row.data.0)?,
            row.lamports,
            row.executable,
        );
        accounts.push((key, account));
    }
    let bank = Bank::new(data.context.slot, accounts);
    if bank.clock().is_none_or(|clock| clock.slot != bank.slot()) {
        return Err("Clock sysvar absent, invalid or from another slot".into());
    }
    Ok(bank)
}

fn pool_entry(bank: &Bank, plan: &PoolPlan) -> std::result::Result<PoolEntry, QuoteError> {
    for key in &plan.required {
        bank.get(key).ok_or(QuoteError::MissingAccount(*key))?;
    }
    // The sample has no minimum-depth gate. Rank WSOL peers by verified WSOL
    // reserve; cross-token pools have no directly observable WSOL balance.
    let depth = match plan.mints.iter().position(|m| *m == WSOL) {
        Some(i) => {
            let mint = dex::check_mint(bank, &WSOL)?;
            dex::token_vault_amount(bank, &plan.vaults[i], &WSOL, &mint.program, None)?
        }
        None => 0,
    };
    Ok(PoolEntry {
        state: plan.required_state(),
        sol_depth_lamports: depth,
        swap_fee_bps: pool_fee_bps(bank, plan)?,
    })
}

fn route_legs(route: &Route) -> Vec<Value> {
    route
        .legs()
        .iter()
        .map(|leg| {
            json!({
                "pool": leg.pool.to_string(), "dex": leg.dex,
                "mint_in": leg.mint_in.to_string(), "mint_out": leg.mint_out.to_string(),
            })
        })
        .collect()
}

fn financial_decision(gross: i128, net: i128, minimum: u64) -> (&'static str, &'static str) {
    if gross <= 0 {
        ("rejected", "GROSS_NONPOSITIVE")
    } else if net <= 0 {
        ("rejected", "COSTS_CONSUME_GROSS")
    } else if net < i128::from(minimum) {
        ("rejected", "NET_BELOW_MINIMUM")
    } else {
        ("passes_model", "NET_MEETS_MINIMUM")
    }
}

fn need_accounts(keys: &BTreeSet<Pubkey>, slot: u64) -> Result<Value> {
    if keys.len() > ACCOUNT_BATCH_LIMIT {
        return Err("quote dependencies exceed a single 100-account bank".into());
    }
    Ok(json!({"status":"need_accounts", "slot":slot,
        "keys":keys.iter().map(ToString::to_string).collect::<Vec<_>>() }))
}

fn calculate(snapshot: Snapshot) -> Result<Value> {
    let model = snapshot.model;
    if model.amount_in_lamports == 0 {
        return Err("input must be positive".into());
    }
    let fees = model.fees()?;
    if snapshot
        .pools
        .iter()
        .any(|pool| !DEMO_POOLS.contains(&pool.as_str()))
    {
        return Err("unsupported pool address for this public demonstration".into());
    }
    let pools = unique_keys(&snapshot.pools)?;
    let keys = unique_keys(&snapshot.keys)?;
    let bank = decode_bank(&keys, snapshot.bank)?;
    let requested: BTreeSet<_> = keys.into_iter().collect();
    if !requested.contains(&CLOCK) || pools.iter().any(|key| !requested.contains(key)) {
        return Err("clock and pool headers must be in the requested bank".into());
    }
    let mut next = requested.clone();
    let mut unavailable = Vec::new();
    let mut entries = Vec::new();
    for &pool in &pools {
        let entry = pool_plan(&bank, pool).and_then(|plan| {
            next.extend(plan.watch.iter().copied());
            pool_entry(&bank, &plan)
        });
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                if let QuoteError::MissingAccount(key) = error {
                    next.insert(key);
                }
                unavailable.push(json!({"pool":pool.to_string(),"reason":error.to_string()}));
            }
        }
    }
    if next != requested {
        return need_accounts(&next, bank.slot());
    }
    let pool_count = entries.len();
    let graph = RouteGraph::new(entries, 0)?;
    let mut seen = BTreeSet::new();
    let mut routes = Vec::new();
    let mut reasons = BTreeMap::new();
    let mut calculated = 0u32;
    let mut passing = 0u32;
    for route in pools.iter().flat_map(|key| graph.routes_for_update(key)) {
        let path: Vec<_> = route
            .legs()
            .iter()
            .map(|leg| (leg.pool, leg.mint_in))
            .collect();
        if !seen.insert(path) {
            continue;
        }
        let mut legs = route_legs(route);
        let quote = quote_route(&bank, route, model.amount_in_lamports);
        let (decision, reason, mut row) = match quote {
            Ok(quote) => {
                let gross = quote.gross_profit();
                let net = gross - i128::from(fees);
                // JSON uses signed/unsigned 64-bit numbers. Reject unrepresentable
                // values instead of rounding or rendering them as floating point.
                let gross_json = i64::try_from(gross)?;
                let net_json = i64::try_from(net)?;
                let (decision, reason) = financial_decision(gross, net, model.min_net_lamports);
                for (leg, quoted) in legs.iter_mut().zip(&quote.legs) {
                    leg["amount_in"] = json!(quoted.amount_in);
                    leg["amount_out"] = json!(quoted.amount_out);
                }
                calculated += 1;
                passing += u32::from(decision == "passes_model");
                (
                    decision,
                    reason,
                    json!({"amount_out":quote.amount_out,
                    "gross_lamports":gross_json,"net_lamports":net_json}),
                )
            }
            Err(error) => {
                if let QuoteError::MissingAccount(key) = error {
                    next.insert(key);
                }
                (
                    "unavailable",
                    "QUOTE_UNAVAILABLE",
                    json!({"error":error.to_string()}),
                )
            }
        };
        row["amount_in"] = json!(model.amount_in_lamports);
        row["legs"] = json!(legs);
        row["decision"] = json!(decision);
        row["reason"] = json!(reason);
        *reasons.entry(reason).or_insert(0u32) += 1;
        routes.push(row);
    }
    if next != requested {
        return need_accounts(&next, bank.slot());
    }
    Ok(
        json!({"status":"complete","slot":bank.slot(),"clock_unix_timestamp":bank.clock().unwrap().unix_timestamp,
        "cost_model":model,"pools_requested":pools.len(),"pools_available":pool_count,"pools_unavailable":unavailable,
        "routes_considered":routes.len(),"quotes_calculated":calculated,"candidates_passing":passing,
        "quotes_unavailable":routes.len()-calculated as usize,"reasons":reasons,"routes":routes}),
    )
}

fn main() -> Result<()> {
    let input = serde_json::from_reader(io::stdin().lock())?;
    println!("{}", calculate(input)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fees_and_threshold_have_distinct_decisions() {
        assert_eq!(financial_decision(-20, -25, 1).1, "GROSS_NONPOSITIVE");
        assert_eq!(financial_decision(5, 0, 0).1, "COSTS_CONSUME_GROSS");
        assert_eq!(financial_decision(10, 4, 5).1, "NET_BELOW_MINIMUM");
        assert_eq!(financial_decision(10, 5, 5).0, "passes_model");
    }

    #[test]
    fn rpc_bank_requires_the_exact_row_count_and_matching_clock_slot() {
        let clock_owner = "Sysvar1111111111111111111111111111111111111";
        let mut clock = [0u8; 40];
        clock[0..8].copy_from_slice(&9u64.to_le_bytes());
        let raw = json!({"context":{"slot":10},"value":[{"owner":clock_owner,"lamports":1,
                       "executable":false,"data":[STANDARD.encode(clock),"base64"]}]});
        assert!(decode_bank(&[], serde_json::from_value(raw.clone()).unwrap()).is_err());
        assert!(decode_bank(&[CLOCK], serde_json::from_value(raw.clone()).unwrap()).is_err());
        let mut same_slot = raw;
        same_slot["context"]["slot"] = json!(9);
        assert!(decode_bank(&[CLOCK], serde_json::from_value(same_slot).unwrap()).is_ok());
    }
}
