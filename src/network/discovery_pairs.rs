//! Targeted HTTP discovery for configured mint pairs. The provider supplies
//! candidate addresses. The indexer still checks account owner and on-chain mints.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use futures_util::{StreamExt, pin_mut, stream};
use reqwest::{Client, StatusCode};
use serde_json::Value;

use crate::{
    router::graph::{USDC, USDT, WSOL},
    state::Pubkey,
};

use super::NetworkError;

const ENDPOINT: &str = "https://api.dexscreener.com/token-pairs/v1/solana/";
// https://docs.dexscreener.com/api/reference lists 300 requests per minute.
const REQUEST_INTERVAL: Duration = Duration::from_millis(250);
const MAX_IN_FLIGHT: usize = 4;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

type MintPair = [Pubkey; 2];

fn query_token([a, b]: MintPair) -> Pubkey {
    let a_anchor = [WSOL, USDC, USDT].contains(&a);
    let b_anchor = [WSOL, USDC, USDT].contains(&b);
    match (a_anchor, b_anchor) {
        (true, false) => b,
        (false, true) => a,
        (true, true) if b == WSOL => b,
        (true, true) if a == WSOL => a,
        (true, true) => USDC,
        (false, false) => a,
    }
}

fn read_key(value: &Value) -> Option<Pubkey> {
    let key = value.as_str()?.parse().ok()?;
    (key != Pubkey::default()).then_some(key)
}

fn matched_pool(
    row: &Value,
    requested_token: Pubkey,
    pairs: &BTreeSet<MintPair>,
) -> Option<(Pubkey, MintPair)> {
    if row["chainId"].as_str() != Some("solana")
        || !matches!(
            row["dexId"].as_str(),
            Some("orca" | "raydium" | "meteora" | "pumpswap")
        )
    {
        return None;
    }
    let mut mints = [
        read_key(&row["baseToken"]["address"])?,
        read_key(&row["quoteToken"]["address"])?,
    ];
    mints.sort_unstable();
    if mints[0] == mints[1] || !mints.contains(&requested_token) || !pairs.contains(&mints) {
        return None;
    }
    Some((read_key(&row["pairAddress"])?, mints))
}

pub(super) async fn token_rows(client: &Client, token: Pubkey) -> Result<Vec<Value>, &'static str> {
    let mut response = client
        .get(format!("{ENDPOINT}{token}"))
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                "timeout"
            } else {
                "connection"
            }
        })?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err("rate limited");
    }
    if !response.status().is_success() {
        return Err("non-success response");
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
    {
        return Err("response exceeds the size limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "response read failed")? {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err("response exceeds the size limit");
        }
        bytes.extend(chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid JSON")
}

pub(super) async fn shortlist_pool_addresses(
    pairs: &BTreeSet<MintPair>,
) -> Result<BTreeMap<Pubkey, BTreeSet<MintPair>>, NetworkError> {
    let mut candidates = BTreeMap::<Pubkey, BTreeSet<MintPair>>::new();
    if pairs.is_empty() {
        return Ok(candidates);
    }
    let client = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "solana-arb-rust-discovery/",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| NetworkError::Discovery("cannot initialize HTTP client"))?;
    let tokens: BTreeSet<_> = pairs.iter().copied().map(query_token).collect();
    let attempted = tokens.len();
    let client = &client;
    let responses = stream::iter(tokens)
        .then(|token| async move {
            tokio::time::sleep(REQUEST_INTERVAL).await;
            token
        })
        .map(move |token| async move { (token, token_rows(client, token).await) })
        .buffer_unordered(MAX_IN_FLIGHT);
    pin_mut!(responses);
    let mut failures = 0;
    let mut first_error = None;
    while let Some((token, response)) = responses.next().await {
        match response {
            Ok(rows) => {
                for (address, pair) in rows
                    .iter()
                    .filter_map(|row| matched_pool(row, token, pairs))
                {
                    candidates.entry(address).or_default().insert(pair);
                }
            }
            Err(error) => {
                failures += 1;
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        if failures == attempted {
            return Err(NetworkError::Discovery(error));
        }
        eprintln!(
            "DEX Screener shortlist coverage: {failures}/{attempted} lookups failed ({error})"
        );
    }
    Ok(candidates)
}


