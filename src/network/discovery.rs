//! Public HTTP pool catalog. Reported TVL is a screening input. Mint policy,
//! executable depth and fees still require the indexer. PumpSwap catalog entries
//! also require pool account identity verification through finalized Solana RPC.
//! Raydium: https://api-v3.raydium.io/docs/
//! Meteora: https://dlmm.datapi.meteora.ag/swagger-ui/
//! Orca: https://docs.orca.so/api-reference/whirlpools
//! PumpSwap: https://api.geckoterminal.com/docs/index.html

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{StreamExt, stream};

use reqwest::{Client, Url};
use serde::{Serialize, Serializer};
use serde_json::Value;
use solana_pubkey::pubkey;
use thiserror::Error;

use crate::{
    dex::{self, DexKind},
    router::graph::{USDC, USDT, WSOL},
    state::{Bank, Pubkey, StateStore},
};

use super::{
    discovery_pairs::token_rows,
    indexer,
    rpc::{ACCOUNT_BATCH_LIMIT, Rpc},
};

pub const MAX_PAIRS: usize = 150;
const MAX_PAGES: u16 = 16;
const MAX_PAGE_SIZE: u16 = 500;
const MAX_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
const MAX_POOLS_PER_VENUE_PER_PAIR: usize = 3;
const MAX_CURSOR_BYTES: usize = 4_096;
const GECKOTERMINAL_PAGE_SIZE: usize = 20;
const MAINNET_RPC: &str = "https://api.mainnet-beta.solana.com/";

type MintPair = [Pubkey; 2];

const EXCLUDED_MAJOR_MINTS: [Pubkey; 5] = [
    pubkey!("3NZ9JMVBmGAqocybic2c7LQCJScmgsAZ6vQqTDzcqmJh"), // Portal WBTC
    pubkey!("7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs"), // Portal WETH
    pubkey!("mSoLzYCxHdYgdzU16g5QSh3i5K3z3KZK7ytfqcJm7So"),  // mSOL
    pubkey!("J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn"), // JitoSOL
    pubkey!("cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),  // cbBTC
];

pub(super) fn contains_excluded_mint(mints: MintPair) -> bool {
    mints.iter().any(|mint| EXCLUDED_MAJOR_MINTS.contains(mint))
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct DiscoveryConfig {
    pub min_liquidity_usd: f64,
    pub min_volume_24h_usd: f64,
    pub max_pages: u16,
    pub page_size: u16,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            min_liquidity_usd: 10_000.0,
            min_volume_24h_usd: 1_000.0,
            max_pages: 6,
            page_size: 250,
        }
    }
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("invalid discovery thresholds or pagination limits")]
    Config,
    #[error("cannot initialize the discovery HTTP client")]
    Client,
    #[error("medium discovery cannot verify market data: {0}")]
    Medium(&'static str),
    #[error("strict discovery cannot verify finalized pool banks: {0}")]
    StrictIndex(#[from] indexer::IndexError),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    Raydium,
    Meteora,
    Orca,
    PumpSwap,
}

#[derive(Clone, Copy)]
enum MarketQuery {
    Liquidity,
    Volume,
    WalletPair(MintPair),
}

impl MarketQuery {
    fn by_volume(self) -> bool {
        !matches!(self, Self::Liquidity)
    }
}

impl Venue {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Raydium => "https://api-v3.raydium.io/pools/info/list",
            Self::Meteora => "https://dlmm.datapi.meteora.ag/pools",
            Self::Orca => "https://api.orca.so/v2/solana/pools",
            Self::PumpSwap => {
                "https://api.geckoterminal.com/api/v2/networks/solana/dexes/pumpswap/pools"
            }
        }
    }

    fn query_endpoint(self, target: MarketQuery) -> &'static str {
        if matches!((self, target), (Self::Raydium, MarketQuery::WalletPair(_))) {
            "https://api-v3.raydium.io/pools/info/mint"
        } else {
            self.endpoint()
        }
    }

    fn request(
        self,
        config: DiscoveryConfig,
        page: u16,
        cursor: Option<&str>,
        target: MarketQuery,
    ) -> Url {
        let mut url =
            Url::parse(self.query_endpoint(target)).expect("fixed official discovery URL");
        let page_size = config.page_size.to_string();
        let page = page.to_string();
        let min_tvl = config.min_liquidity_usd.to_string();
        {
            let mut query = url.query_pairs_mut();
            match self {
                Self::Raydium => {
                    query.extend_pairs([
                        ("poolType", "all"),
                        (
                            "poolSortField",
                            if target.by_volume() {
                                "volume24h"
                            } else {
                                "liquidity"
                            },
                        ),
                        ("sortType", "desc"),
                        ("pageSize", &page_size),
                        ("page", &page),
                    ]);
                    if let MarketQuery::WalletPair([a, b]) = target {
                        query.append_pair("mint1", &a.to_string());
                        query.append_pair("mint2", &b.to_string());
                    }
                }
                Self::Meteora => {
                    let filter = format!(
                        "tvl>={min_tvl}&&volume_24h>={}&&is_blacklisted=false",
                        config.min_volume_24h_usd
                    );
                    query.extend_pairs([
                        (
                            "sort_by",
                            if target.by_volume() {
                                "volume_24h:desc"
                            } else {
                                "tvl:desc"
                            },
                        ),
                        ("filter_by", &filter),
                        ("page_size", &page_size),
                        ("page", &page),
                    ]);
                }
                Self::Orca => {
                    query.extend_pairs([
                        ("sortBy", if target.by_volume() { "volume" } else { "tvl" }),
                        ("sortDirection", "desc"),
                        ("stats", "24h"),
                        ("isWavebreak", "false"),
                        ("includeBlocked", "false"),
                        ("minTvl", &min_tvl),
                        ("size", &page_size),
                    ]);
                    if let Some(cursor) = cursor {
                        query.append_pair("next", cursor);
                    }
                    if let MarketQuery::WalletPair([a, b]) = target {
                        query.append_pair("tokensBothOf", &format!("{a},{b}"));
                    }
                }
                Self::PumpSwap => {
                    query.extend_pairs([("page", page.as_str()), ("sort", "h24_volume_usd_desc")]);
                }
            }
        }
        url
    }
}

#[derive(Debug, Serialize)]
pub struct SourceCoverage {
    pub venue: Venue,
    pub endpoint: &'static str,
    pub pages_read: u16,
    pub rows_read: usize,
    pub rows_rejected: usize,
    pub pools_admitted: usize,
    pub page_limit_reached: bool,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onchain_verification: Option<OnchainVerification>,
}

#[derive(Debug, Serialize)]
pub struct OnchainVerification {
    pub endpoint: &'static str,
    pub candidates: usize,
    pub checked: usize,
    pub verified: usize,
    pub finalized_slots: Vec<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiscoveredPool {
    #[serde(serialize_with = "serialize_key")]
    pub address: Pubkey,
    pub venue: Venue,
    pub dex: DexKind,
    pub liquidity_usd: f64,
    pub volume_24h_usd: f64,
    pub estimated_fee_bps: Option<u16>,
}

#[derive(Debug, Serialize)]
pub struct DiscoveredPair {
    #[serde(serialize_with = "serialize_keys")]
    pub mints: MintPair,
    pub two_pool: bool,
    pub three_pool: bool,
    pub pools: Vec<DiscoveredPool>,
}

#[derive(Debug, Serialize)]
pub struct Triangle {
    #[serde(serialize_with = "serialize_keys")]
    pub mint_path: [Pubkey; 4],
    #[serde(serialize_with = "serialize_keys")]
    pub pool_path: [Pubkey; 3],
    pub bottleneck_liquidity_usd: f64,
    pub bottleneck_volume_24h_usd: f64,
}

#[derive(Debug, Serialize)]
pub struct DiscoveryReport {
    pub config: DiscoveryConfig,
    pub sources: [SourceCoverage; 4],
    pub pairs: Vec<DiscoveredPair>,
    pub triangles: Vec<Triangle>,
    #[serde(serialize_with = "serialize_keys")]
    pub pool_seeds: Vec<Pubkey>,
    pub pair_limit_reached: bool,
    pub conflicting_pool_addresses: usize,
}

fn serialize_key<S: Serializer>(key: &Pubkey, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(key)
}

fn serialize_keys<S: Serializer>(keys: &[Pubkey], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(keys.iter().map(ToString::to_string))
}

enum NextPage {
    Done,
    Number,
    Cursor(String),
}

fn pool_array(value: &Value) -> Result<&[Value], &'static str> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or("unexpected pool list")
}

fn page_fields(
    venue: Venue,
    page: u16,
    response: &Value,
) -> Result<(&[Value], NextPage), &'static str> {
    match venue {
        Venue::Raydium if response["success"].as_bool() == Some(true) => {
            let body = &response["data"];
            let rows = pool_array(&body["data"])?;
            match body["hasNextPage"].as_bool() {
                Some(false) => Ok((rows, NextPage::Done)),
                Some(true) if !rows.is_empty() => Ok((rows, NextPage::Number)),
                _ => Err("invalid page indicator"),
            }
        }
        Venue::Raydium => Err("provider rejected pool catalog request"),
        Venue::Meteora => {
            let rows = pool_array(&response["data"])?;
            if response["current_page"].as_u64() != Some(u64::from(page)) {
                return Err("provider returned a different page");
            }
            let pages = response["pages"].as_u64().ok_or("missing page count")?;
            if u64::from(page) >= pages {
                Ok((rows, NextPage::Done))
            } else if rows.is_empty() {
                Err("empty page before end of pool catalog")
            } else {
                Ok((rows, NextPage::Number))
            }
        }
        Venue::Orca => {
            let rows = pool_array(&response["data"])?;
            let cursor = response
                .pointer("/meta/cursor/next")
                .or_else(|| response.pointer("/meta/next"));
            match cursor {
                Some(Value::Null) => Ok((rows, NextPage::Done)),
                Some(Value::String(cursor))
                    if !rows.is_empty()
                        && !cursor.is_empty()
                        && cursor.len() <= MAX_CURSOR_BYTES =>
                {
                    Ok((rows, NextPage::Cursor(cursor.clone())))
                }
                _ => Err("invalid cursor response"),
            }
        }
        Venue::PumpSwap => {
            let rows = pool_array(&response["data"])?;
            match rows.len().cmp(&GECKOTERMINAL_PAGE_SIZE) {
                std::cmp::Ordering::Less => Ok((rows, NextPage::Done)),
                std::cmp::Ordering::Equal => Ok((rows, NextPage::Number)),
                std::cmp::Ordering::Greater => Err("invalid GeckoTerminal page size"),
            }
        }
    }
}

async fn get_page(client: &Client, url: Url) -> Result<Value, String> {
    let mut response = client.get(url).send().await.map_err(|error| {
        if error.is_timeout() {
            "request timed out"
        } else {
            "request failed"
        }
        .to_owned()
    })?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
    {
        return Err("response exceeds the size limit".to_owned());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "response read failed".to_owned())?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err("response exceeds the size limit".to_owned());
        }
        bytes.extend(chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid JSON".to_owned())
}

#[derive(Clone)]
struct MarketPool {
    pair: MintPair,
    pool: DiscoveredPool,
}

fn valid_key(value: &Value) -> Option<Pubkey> {
    parse_key(value.as_str()?)
}

fn parse_key(text: &str) -> Option<Pubkey> {
    let key = text.parse().ok()?;
    (key != Pubkey::default()).then_some(key)
}

fn gecko_solana_key(value: &Value) -> Option<Pubkey> {
    parse_key(value.as_str()?.strip_prefix("solana_")?)
}

fn gecko_mint(relationship: &Value) -> Option<Pubkey> {
    let token = &relationship["data"];
    if token["type"].as_str() != Some("token") {
        return None;
    }
    gecko_solana_key(&token["id"])
}

fn number(value: &Value) -> Option<f64> {
    let value = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn estimate_bps(value: f64, scale: f64) -> Option<u16> {
    let scaled = value * scale;
    (scaled <= 10_000.0).then(|| (scaled - 1e-10).ceil() as u16)
}

pub(super) fn ordered_pair(first: Pubkey, second: Pubkey) -> MintPair {
    if first < second {
        [first, second]
    } else {
        [second, first]
    }
}

fn parse_pool(venue: Venue, row: &Value) -> Option<MarketPool> {
    let (address, mint_a, mint_b, liquidity, volume, dex, fee) = match venue {
        Venue::Raydium => {
            let program = valid_key(&row["programId"])?;
            let dex = match DexKind::from_program(program).ok()? {
                dex @ (DexKind::RaydiumClmm | DexKind::RaydiumCpmm | DexKind::RaydiumAmmV4) => dex,
                _ => return None,
            };
            let fee = if row["hasDynamicFee"].as_bool() == Some(true) {
                None
            } else {
                number(&row["feeRate"]).and_then(|fee| estimate_bps(fee, 10_000.0))
            };
            (
                valid_key(&row["id"])?,
                valid_key(&row["mintA"]["address"])?,
                valid_key(&row["mintB"]["address"])?,
                &row["tvl"],
                &row["day"]["volume"],
                dex,
                fee,
            )
        }
        Venue::Meteora => {
            if row["is_blacklisted"].as_bool() == Some(true) {
                return None;
            }
            let fee = || {
                let base = number(&row["pool_config"]["base_fee_pct"])?;
                let variable = number(&row["dynamic_fee_pct"])?;
                estimate_bps(base + variable, 100.0)
            };
            (
                valid_key(&row["address"])?,
                valid_key(&row["token_x"]["address"])?,
                valid_key(&row["token_y"]["address"])?,
                &row["tvl"],
                &row["volume"]["24h"],
                DexKind::MeteoraDlmm,
                fee(),
            )
        }
        Venue::Orca => {
            if row["poolType"]
                .as_str()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("whirlpool"))
            {
                return None;
            }
            let fee = if row["adaptiveFeeEnabled"].as_bool() == Some(true) {
                number(&row["adaptiveFee"]["currentRate"])
            } else {
                number(&row["feeRate"])
            };
            (
                valid_key(&row["address"])?,
                valid_key(&row["tokenMintA"])?,
                valid_key(&row["tokenMintB"])?,
                &row["tvlUsdc"],
                &row["stats"]["24h"]["volume"],
                DexKind::OrcaWhirlpool,
                fee.and_then(|fee| estimate_bps(fee, 0.01)),
            )
        }
        Venue::PumpSwap => {
            let attributes = &row["attributes"];
            let relationships = &row["relationships"];
            let dex = &relationships["dex"]["data"];
            let address = valid_key(&attributes["address"])?;
            if row["type"].as_str() != Some("pool")
                || gecko_solana_key(&row["id"]) != Some(address)
                || dex["type"].as_str() != Some("dex")
                || dex["id"].as_str() != Some("pumpswap")
            {
                return None;
            }
            (
                address,
                gecko_mint(&relationships["base_token"])?,
                gecko_mint(&relationships["quote_token"])?,
                &attributes["reserve_in_usd"],
                &attributes["volume_usd"]["h24"],
                DexKind::PumpSwap,
                None,
            )
        }
    };
    if mint_a == mint_b || contains_excluded_mint([mint_a, mint_b]) {
        return None;
    }
    Some(MarketPool {
        pair: ordered_pair(mint_a, mint_b),
        pool: DiscoveredPool {
            address,
            venue,
            dex,
            liquidity_usd: number(liquidity)?,
            volume_24h_usd: number(volume)?,
            estimated_fee_bps: fee,
        },
    })
}

async fn fetch_venue(
    client: &Client,
    venue: Venue,
    config: DiscoveryConfig,
    target: MarketQuery,
) -> (SourceCoverage, Vec<MarketPool>) {
    let mut coverage = SourceCoverage {
        venue,
        endpoint: venue.query_endpoint(target),
        pages_read: 0,
        rows_read: 0,
        rows_rejected: 0,
        pools_admitted: 0,
        page_limit_reached: false,
        error: None,
        onchain_verification: None,
    };
    let mut pools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut consumed_cursors = BTreeSet::new();
    for page in 1..=config.max_pages {
        let result = get_page(
            client,
            venue.request(config, page, cursor.as_deref(), target),
        )
        .await;
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                coverage.error = Some(error);
                break;
            }
        };
        let (rows, next) = match page_fields(venue, page, &response) {
            Ok(result) => result,
            Err(error) => {
                coverage.error = Some(error.to_owned());
                break;
            }
        };
        coverage.pages_read += 1;
        coverage.rows_read += rows.len();
        for row in rows {
            match parse_pool(venue, row) {
                Some(market)
                    if market.pool.liquidity_usd >= config.min_liquidity_usd
                        && market.pool.volume_24h_usd >= config.min_volume_24h_usd
                        && !matches!(target, MarketQuery::WalletPair(pair) if market.pair != pair) =>
                {
                    pools.push(market)
                }
                _ => coverage.rows_rejected += 1,
            }
        }
        let below_ray_floor = venue == Venue::Raydium
            && rows.last().is_some_and(|row| {
                if target.by_volume() {
                    number(&row["day"]["volume"])
                        .is_some_and(|volume| volume < config.min_volume_24h_usd)
                } else {
                    number(&row["tvl"]).is_some_and(|tvl| tvl < config.min_liquidity_usd)
                }
            });
        if below_ray_floor {
            break;
        }
        match next {
            NextPage::Done => break,
            NextPage::Number => {}
            NextPage::Cursor(next) => {
                if !consumed_cursors.insert(next.clone()) {
                    coverage.error = Some("repeated pagination cursor".to_owned());
                    break;
                }
                cursor = Some(next);
            }
        }
        coverage.page_limit_reached = page == config.max_pages;
    }
    coverage.pools_admitted = pools
        .iter()
        .map(|pool| pool.pool.address)
        .collect::<BTreeSet<_>>()
        .len();
    (coverage, pools)
}

async fn fetch_pumpswap(
    client: &Client,
    config: DiscoveryConfig,
) -> (SourceCoverage, Vec<MarketPool>) {
    let (mut coverage, mut pools) =
        fetch_venue(client, Venue::PumpSwap, config, MarketQuery::Liquidity).await;
    let addresses: Vec<_> = pools
        .iter()
        .map(|market| market.pool.address)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut verification = OnchainVerification {
        endpoint: MAINNET_RPC,
        candidates: addresses.len(),
        checked: 0,
        verified: 0,
        finalized_slots: Vec::new(),
        error: None,
    };
    let mut verified_mints = BTreeMap::new();
    if !addresses.is_empty() {
        match Rpc::new(MAINNET_RPC) {
            Ok(rpc) => {
                for batch in addresses.chunks(ACCOUNT_BATCH_LIMIT) {
                    let read = match rpc.get_multiple_accounts(batch, None).await {
                        Ok(read) => read,
                        Err(error) => {
                            verification.error = Some(error.to_string());
                            break;
                        }
                    };
                    verification.checked += batch.len();
                    verification.finalized_slots.push(read.slot);
                    let bank = Bank::new(
                        read.slot,
                        batch
                            .iter()
                            .copied()
                            .zip(read.rows)
                            .filter_map(|(address, row)| row.map(|account| (address, account))),
                    );
                    for &address in batch {
                        if let Ok([first, second]) =
                            dex::registered_mints(&bank, DexKind::PumpSwap, address)
                        {
                            verified_mints.insert(address, ordered_pair(first, second));
                        }
                    }
                }
            }
            Err(error) => verification.error = Some(error.to_string()),
        }
    }
    let eligible_rows = pools.len();
    pools.retain(|market| verified_mints.get(&market.pool.address) == Some(&market.pair));
    verification.verified = pools
        .iter()
        .map(|market| market.pool.address)
        .collect::<BTreeSet<_>>()
        .len();
    coverage.rows_rejected += eligible_rows - pools.len();
    coverage.pools_admitted = verification.verified;
    coverage.onchain_verification = Some(verification);
    (coverage, pools)
}

#[derive(Clone, Copy)]
struct Score {
    liquidity: f64,
    volume: f64,
}

impl Score {
    fn for_pools<const N: usize>(pools: [&DiscoveredPool; N]) -> Self {
        Self {
            liquidity: pools
                .iter()
                .map(|pool| pool.liquidity_usd)
                .fold(f64::INFINITY, f64::min),
            volume: pools
                .iter()
                .map(|pool| pool.volume_24h_usd)
                .fold(f64::INFINITY, f64::min),
        }
    }

    fn descending(self, other: Self) -> std::cmp::Ordering {
        other
            .liquidity
            .total_cmp(&self.liquidity)
            .then_with(|| other.volume.total_cmp(&self.volume))
    }
}

struct Candidate {
    mint_path: Vec<Pubkey>,
    pool_path: Vec<Pubkey>,
    edges: Vec<MintPair>,
    score: Score,
}

impl Candidate {
    fn new<const N: usize>(mint_path: &[Pubkey], pools: [&DiscoveredPool; N]) -> Self {
        let mut edges: Vec<_> = mint_path
            .windows(2)
            .map(|mints| ordered_pair(mints[0], mints[1]))
            .collect();
        edges.sort_unstable();
        edges.dedup();
        Self {
            mint_path: mint_path.to_vec(),
            pool_path: pools.map(|pool| pool.address).to_vec(),
            edges,
            score: Score::for_pools(pools),
        }
    }

    fn ranking(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .descending(other.score)
            .then_with(|| self.mint_path.cmp(&other.mint_path))
            .then_with(|| self.pool_path.cmp(&other.pool_path))
    }
}

const MEDIUM_MIN_SOL: f64 = 1.5;
const MEDIUM_MAX_SOL: f64 = 40.0;
const MEDIUM_POOL_CAP: usize = 160;
const MAX_MEDIUM_MINTS: usize = 128;
const MAX_MEDIUM_POOLS_PER_EDGE: usize = 12;
const STRICT_POOL_CAP: usize = 100;
const STRICT_MIN_VOLUME_USD: f64 = 5_000.0;
const STRICT_MAX_SWAP_FEE_BPS: u16 = 40;
const STRICT_MIN_SOL_DEPTH: u64 = 2_500_000_000;

#[derive(Debug, Serialize)]
pub struct MediumDiscoveryReport {
    pub sol_usd: f64,
    pub sol_usd_reference_pools: Vec<SolReferencePrice>,
    pub medium_tvl_sol: [f64; 2],
    pub max_pool_seeds: usize,
    pub mint_lookups: usize,
    #[serde(serialize_with = "serialize_keys")]
    pub failed_mint_lookups: Vec<Pubkey>,
    pub reference_sources: [SourceCoverage; 3],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wallet_pair_sources: Vec<WalletPairCoverage>,
    pub owner_verification: OnchainVerification,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<StrictDiscoveryReport>,
    pub pools: Vec<MediumPool>,
    pub routes: Vec<MediumRoute>,
    pub pool_limit_reached: bool,
    #[serde(serialize_with = "serialize_keys")]
    pub pool_seeds: Vec<Pubkey>,
}

#[derive(Debug, Serialize)]
pub struct WalletPairCoverage {
    pub venue: Venue,
    pub endpoint: &'static str,
    pub pairs_checked: usize,
    pub pairs_failed: usize,
    pub pairs_at_page_limit: usize,
    pub pools_admitted: usize,
}

#[derive(Debug, Serialize)]
pub struct SolReferencePrice {
    #[serde(serialize_with = "serialize_key")]
    pub pool: Pubkey,
    pub venue: Venue,
    pub liquidity_usd: f64,
    pub price_usd: f64,
}

#[derive(Debug, Serialize)]
pub struct MediumPool {
    #[serde(serialize_with = "serialize_keys")]
    pub mints: MintPair,
    #[serde(flatten)]
    pub pool: DiscoveredPool,
    pub reported_tvl_sol: f64,
    pub in_medium_band: bool,
    pub stable_bridge: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_evidence: Option<StrictPoolEvidence>,
}

#[derive(Debug, Serialize)]
pub struct StrictDiscoveryReport {
    pub market_observed_at_unix_ms: u128,
    pub min_volume_24h_usd: f64,
    pub max_swap_fee_bps: u16,
    pub min_sol_depth_lamports: u64,
    pub below_volume_threshold: usize,
    pub onchain_index_rejected: usize,
    pub identity_mismatches: usize,
    pub above_fee_cap: usize,
    pub fee_evidence_unavailable: usize,
    pub eligible_pools: Vec<MediumPool>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct StrictPoolEvidence {
    pub volume_source: &'static str,
    pub finalized_slot: u64,
    pub sol_depth_lamports: u64,
    pub swap_fee_bps_ceil: u16,
}

struct StrictVerification {
    owner_verification: OnchainVerification,
    report: StrictDiscoveryReport,
    evidence: BTreeMap<Pubkey, StrictPoolEvidence>,
}

#[derive(Debug, Serialize)]
pub struct MediumRoute {
    #[serde(serialize_with = "serialize_keys")]
    pub mint_path: Vec<Pubkey>,
    #[serde(serialize_with = "serialize_keys")]
    pub pool_path: Vec<Pubkey>,
    pub nonbridge_medium_pools: usize,
}

fn stable_sol_edge(pair: MintPair) -> bool {
    pair.contains(&WSOL) && (pair.contains(&USDC) || pair.contains(&USDT))
}

fn wallet_base_pairs(mints: &BTreeSet<Pubkey>) -> BTreeSet<MintPair> {
    let bases = [WSOL, USDC, USDT];
    bases
        .into_iter()
        .filter(|base| mints.contains(base))
        .flat_map(|base| {
            mints
                .iter()
                .copied()
                .map(move |mint| ordered_pair(base, mint))
        })
        .filter(|&pair| {
            pair[0] != pair[1] && (stable_sol_edge(pair) || token_in_base_market(pair).is_some())
        })
        .collect()
}

async fn fetch_wallet_pairs(
    client: &Client,
    venue: Venue,
    pairs: &BTreeSet<MintPair>,
    config: DiscoveryConfig,
) -> (WalletPairCoverage, Vec<MarketPool>) {
    let endpoint = venue.query_endpoint(MarketQuery::WalletPair([WSOL, USDC]));
    let config = DiscoveryConfig {
        max_pages: config.max_pages.min(4),
        ..config
    };
    let fetched = stream::iter(pairs.iter().copied())
        .then(|pair| async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            pair
        })
        .map(|pair| fetch_venue(client, venue, config, MarketQuery::WalletPair(pair)))
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    let mut coverage = WalletPairCoverage {
        venue,
        endpoint,
        pairs_checked: fetched.len(),
        pairs_failed: 0,
        pairs_at_page_limit: 0,
        pools_admitted: 0,
    };
    let mut pools = Vec::new();
    for (source, rows) in fetched {
        coverage.pairs_failed += usize::from(source.error.is_some());
        coverage.pairs_at_page_limit += usize::from(source.page_limit_reached);
        pools.extend(rows);
    }
    coverage.pools_admitted = pools.len();
    (coverage, pools)
}

fn in_medium_band(pool: &DiscoveredPool, sol_usd: f64) -> bool {
    (MEDIUM_MIN_SOL..=MEDIUM_MAX_SOL).contains(&(pool.liquidity_usd / sol_usd))
}

fn strict_volume(value: f64) -> bool {
    value.is_finite() && value >= STRICT_MIN_VOLUME_USD
}

fn medium_pool(
    item: &MarketPool,
    sol_usd: f64,
    strict_evidence: Option<StrictPoolEvidence>,
) -> MediumPool {
    MediumPool {
        mints: item.pair,
        pool: item.pool.clone(),
        reported_tvl_sol: item.pool.liquidity_usd / sol_usd,
        in_medium_band: in_medium_band(&item.pool, sol_usd),
        stable_bridge: stable_sol_edge(item.pair),
        strict_evidence,
    }
}

fn targeted_market(row: &Value, mints: &BTreeSet<Pubkey>) -> Option<MarketPool> {
    if row["chainId"].as_str() != Some("solana") {
        return None;
    }
    let (venue, dex) = match row["dexId"].as_str()? {
        "raydium" => (Venue::Raydium, DexKind::RaydiumClmm),
        "meteora" => (Venue::Meteora, DexKind::MeteoraDlmm),
        "orca" => (Venue::Orca, DexKind::OrcaWhirlpool),
        "pumpswap" => (Venue::PumpSwap, DexKind::PumpSwap),
        _ => return None,
    };
    let first = valid_key(&row["baseToken"]["address"])?;
    let second = valid_key(&row["quoteToken"]["address"])?;
    let pair = ordered_pair(first, second);
    if first == second
        || contains_excluded_mint(pair)
        || !mints.contains(&first)
        || !mints.contains(&second)
        || (!stable_sol_edge(pair) && token_in_base_market(pair).is_none())
    {
        return None;
    }
    let liquidity = number(&row["liquidity"]["usd"])?;
    let volume = number(&row["volume"]["h24"])?;
    if liquidity == 0.0 || volume == 0.0 {
        return None;
    }
    Some(MarketPool {
        pair,
        pool: DiscoveredPool {
            address: valid_key(&row["pairAddress"])?,
            venue,
            // A targeted API label is a family hint. Finalized owners fix
            // the individual DEX and reject unrelated programs below.
            dex,
            liquidity_usd: liquidity,
            volume_24h_usd: volume,
            estimated_fee_bps: None,
        },
    })
}

fn venue_for_dex(dex: DexKind) -> Venue {
    match dex {
        DexKind::RaydiumClmm | DexKind::RaydiumCpmm | DexKind::RaydiumAmmV4 => Venue::Raydium,
        DexKind::MeteoraDlmm => Venue::Meteora,
        DexKind::OrcaWhirlpool => Venue::Orca,
        DexKind::PumpSwap => Venue::PumpSwap,
    }
}

fn sol_reference(mut prices: Vec<(f64, DiscoveredPool)>) -> Option<(f64, Vec<SolReferencePrice>)> {
    prices.sort_unstable_by(|(_, a), (_, b)| {
        b.liquidity_usd
            .total_cmp(&a.liquidity_usd)
            .then_with(|| a.address.cmp(&b.address))
    });
    let mut seen = BTreeSet::new();
    prices.retain(|(_, pool)| seen.insert(pool.address));
    prices.truncate(5);
    if prices.len() < 3 {
        return None;
    }
    prices.sort_unstable_by(|(a, _), (b, _)| a.total_cmp(b));
    Some((
        prices[prices.len() / 2].0,
        prices
            .into_iter()
            .map(|(price_usd, pool)| SolReferencePrice {
                pool: pool.address,
                venue: pool.venue,
                liquidity_usd: pool.liquidity_usd,
                price_usd,
            })
            .collect(),
    ))
}

async fn verify_targeted_owners(
    pools: BTreeMap<Pubkey, MarketPool>,
    endpoint: &str,
) -> (BTreeMap<Pubkey, MarketPool>, OnchainVerification) {
    let mut status = OnchainVerification {
        endpoint: "finalized Solana RPC",
        candidates: pools.len(),
        checked: 0,
        verified: 0,
        finalized_slots: Vec::new(),
        error: None,
    };
    let Ok(rpc) = Rpc::new(endpoint) else {
        status.error = Some("invalid finalized account endpoint".into());
        return (BTreeMap::new(), status);
    };
    let keys: Vec<_> = pools.keys().copied().collect();
    let mut verified = BTreeMap::new();
    for batch in keys.chunks(ACCOUNT_BATCH_LIMIT) {
        let read = match rpc.get_multiple_accounts(batch, None).await {
            Ok(read) => read,
            Err(error) => {
                status.error.get_or_insert_with(|| error.to_string());
                continue;
            }
        };
        status.finalized_slots.push(read.slot);
        status.checked += batch.len();
        for (&address, account) in batch.iter().zip(read.rows) {
            let Some(account) = account.filter(|account| !account.executable) else {
                continue;
            };
            let Ok(dex) = DexKind::from_program(account.owner) else {
                continue;
            };
            let mut market = pools[&address].clone();
            if venue_for_dex(dex) != market.pool.venue {
                continue;
            }
            market.pool.dex = dex;
            verified.insert(address, market);
        }
    }
    status.verified = verified.len();
    (verified, status)
}

async fn verify_strict_pools(
    pools: &mut BTreeMap<Pubkey, MarketPool>,
    official_volume: &BTreeMap<Pubkey, &'static str>,
    endpoint: &str,
    sol_usd: f64,
) -> Result<StrictVerification, DiscoveryError> {
    let market_observed_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DiscoveryError::Medium("invalid market observation timestamp"))?
        .as_millis();
    let before_volume = pools.len();
    pools.retain(|_, market| strict_volume(market.pool.volume_24h_usd));
    if pools.is_empty() {
        return Err(DiscoveryError::Medium(
            "no pools have explicit eligible 24-hour USD volume",
        ));
    }
    let rpc = Rpc::new(endpoint).map_err(indexer::IndexError::from)?;
    let addresses: Vec<_> = pools.keys().copied().collect();
    let snapshot = indexer::refresh(
        &rpc,
        &StateStore::default(),
        &addresses,
        &[],
        STRICT_MIN_SOL_DEPTH,
    )
    .await?;
    let mut finalized_slots = BTreeSet::new();
    let mut identity_mismatches = 0;
    let mut above_fee_cap = 0;
    let mut fee_evidence_unavailable = 0;
    let mut strict_evidence = BTreeMap::new();
    pools.retain(|address, market| {
        let Some(indexed) = snapshot.pools.get(address) else {
            return false;
        };
        let dex = indexed.plan.dex;
        let [first, second] = indexed.plan.mints;
        if market.pair != ordered_pair(first, second) || market.pool.venue != venue_for_dex(dex) {
            identity_mismatches += 1;
            return false;
        }
        let slot = indexed.bank.slot();
        finalized_slots.insert(slot);
        let Ok(fee) = indexer::pool_fee_bps(&indexed.bank, &indexed.plan) else {
            fee_evidence_unavailable += 1;
            return false;
        };
        if fee > STRICT_MAX_SWAP_FEE_BPS {
            above_fee_cap += 1;
            return false;
        }
        market.pool.dex = dex;
        market.pool.estimated_fee_bps = Some(fee);
        strict_evidence.insert(
            *address,
            StrictPoolEvidence {
                volume_source: official_volume
                    .get(address)
                    .copied()
                    .unwrap_or("https://api.dexscreener.com/token-pairs/v1/solana/"),
                finalized_slot: slot,
                sol_depth_lamports: indexed.entry.sol_depth_lamports,
                swap_fee_bps_ceil: fee,
            },
        );
        true
    });
    let status = OnchainVerification {
        endpoint: "finalized Solana RPC",
        candidates: addresses.len(),
        checked: addresses.len(),
        verified: snapshot.pools.len() - identity_mismatches,
        finalized_slots: finalized_slots.into_iter().collect(),
        error: None,
    };
    let strict = StrictDiscoveryReport {
        market_observed_at_unix_ms,
        min_volume_24h_usd: STRICT_MIN_VOLUME_USD,
        max_swap_fee_bps: STRICT_MAX_SWAP_FEE_BPS,
        min_sol_depth_lamports: STRICT_MIN_SOL_DEPTH,
        below_volume_threshold: before_volume - addresses.len(),
        onchain_index_rejected: addresses.len() - snapshot.pools.len(),
        identity_mismatches,
        above_fee_cap,
        fee_evidence_unavailable,
        eligible_pools: pools
            .values()
            .map(|market| medium_pool(market, sol_usd, Some(strict_evidence[&market.pool.address])))
            .collect(),
    };
    Ok(StrictVerification {
        owner_verification: status,
        report: strict,
        evidence: strict_evidence,
    })
}

struct MediumCandidate<'a> {
    mints: Vec<Pubkey>,
    pools: Vec<&'a DiscoveredPool>,
    outside: usize,
    pump: usize,
    volume: f64,
}

impl<'a> MediumCandidate<'a> {
    fn new<const N: usize>(mints: &[Pubkey], pools: [&'a DiscoveredPool; N], sol_usd: f64) -> Self {
        let active = &pools[usize::from(N == 3)..];
        Self {
            mints: mints.to_vec(),
            pools: pools.into(),
            outside: active
                .iter()
                .filter(|pool| !in_medium_band(pool, sol_usd))
                .count(),
            pump: active
                .iter()
                .filter(|pool| pool.venue == Venue::PumpSwap)
                .count(),
            volume: active
                .iter()
                .map(|pool| pool.volume_24h_usd)
                .fold(f64::INFINITY, f64::min),
        }
    }

    fn ranking(&self, other: &Self, by_volume: bool) -> std::cmp::Ordering {
        let preference = (self.outside, self.pump, Reverse(self.pools.len())).cmp(&(
            other.outside,
            other.pump,
            Reverse(other.pools.len()),
        ));
        let volume = other.volume.total_cmp(&self.volume);
        let rank = if by_volume {
            volume.then(preference)
        } else {
            preference.then(volume)
        };
        rank.then_with(|| self.mints.cmp(&other.mints))
            .then_with(|| {
                self.pools
                    .iter()
                    .map(|p| p.address)
                    .cmp(other.pools.iter().map(|p| p.address))
            })
    }
}

fn medium_routes(
    pools: &BTreeMap<Pubkey, MarketPool>,
    sol_usd: f64,
    cap: usize,
    by_volume: bool,
) -> (Vec<Pubkey>, Vec<MediumRoute>, bool) {
    let mut by_pair = BTreeMap::<MintPair, Vec<_>>::new();
    for market in pools.values() {
        by_pair.entry(market.pair).or_default().push(&market.pool);
    }
    for (&pair, rows) in &mut by_pair {
        if stable_sol_edge(pair) {
            rows.retain(|pool| {
                pool.estimated_fee_bps
                    .is_some_and(|fee| (1..=5).contains(&fee))
            });
            rows.sort_unstable_by(|a, b| {
                b.liquidity_usd
                    .total_cmp(&a.liquidity_usd)
                    .then_with(|| a.address.cmp(&b.address))
            });
            rows.truncate(3);
        } else {
            rows.retain(|pool| pool.liquidity_usd / sol_usd >= MEDIUM_MIN_SOL);
            rows.sort_unstable_by(|a, b| {
                let preference = (!in_medium_band(a, sol_usd), a.venue == Venue::PumpSwap)
                    .cmp(&(!in_medium_band(b, sol_usd), b.venue == Venue::PumpSwap));
                let volume = b.volume_24h_usd.total_cmp(&a.volume_24h_usd);
                let rank = if by_volume {
                    volume.then(preference)
                } else {
                    preference.then(volume)
                };
                rank.then_with(|| a.address.cmp(&b.address))
            });
            rows.truncate(MAX_MEDIUM_POOLS_PER_EDGE);
        }
    }
    let mut candidates = Vec::new();
    for (&pair, ends) in &by_pair {
        if !pair.contains(&WSOL) {
            continue;
        }
        let Some(token) = token_in_base_market(pair) else {
            continue;
        };
        for (i, &first) in ends.iter().enumerate() {
            for &last in &ends[i + 1..] {
                candidates.push(MediumCandidate::new(
                    &[WSOL, token, WSOL],
                    [first, last],
                    sol_usd,
                ));
            }
        }
        for stable in [USDC, USDT] {
            let (Some(bridges), Some(middles)) = (
                by_pair.get(&ordered_pair(WSOL, stable)),
                by_pair.get(&ordered_pair(stable, token)),
            ) else {
                continue;
            };
            for &first in bridges {
                for &middle in middles {
                    for &last in ends {
                        candidates.push(MediumCandidate::new(
                            &[WSOL, stable, token, WSOL],
                            [first, middle, last],
                            sol_usd,
                        ));
                    }
                }
            }
        }
    }
    candidates.sort_unstable_by(|a, b| a.ranking(b, by_volume));
    let mut unique = BTreeSet::new();
    let mut seeds = Vec::new();
    let mut routes = Vec::new();
    let mut limited = false;
    for candidate in candidates {
        let paths: Vec<_> = candidate.pools.iter().map(|pool| pool.address).collect();
        let add = paths.iter().filter(|key| !unique.contains(*key)).count();
        if add == 0 {
            continue;
        }
        if unique.len() + add > cap {
            limited = true;
            continue;
        }
        for &key in &paths {
            if unique.insert(key) {
                seeds.push(key);
            }
        }
        routes.push(MediumRoute {
            mint_path: candidate.mints,
            nonbridge_medium_pools: paths.len() - usize::from(paths.len() == 3) - candidate.outside,
            pool_path: paths,
        });
    }
    (seeds, routes, limited)
}

pub async fn discover_medium(
    wallet_mints: &[Pubkey],
    rpc_endpoint: &str,
) -> Result<MediumDiscoveryReport, DiscoveryError> {
    discover_medium_with_policy(wallet_mints, rpc_endpoint, false).await
}

pub async fn discover_medium_strict(
    wallet_mints: &[Pubkey],
    rpc_endpoint: &str,
) -> Result<MediumDiscoveryReport, DiscoveryError> {
    discover_medium_with_policy(wallet_mints, rpc_endpoint, true).await
}

async fn discover_medium_with_policy(
    wallet_mints: &[Pubkey],
    rpc_endpoint: &str,
    strict: bool,
) -> Result<MediumDiscoveryReport, DiscoveryError> {
    let mints: BTreeSet<_> = wallet_mints
        .iter()
        .copied()
        .filter(|mint| !EXCLUDED_MAJOR_MINTS.contains(mint))
        .collect();
    if mints.len() < 3
        || mints.len() > MAX_MEDIUM_MINTS
        || !mints.contains(&WSOL)
        || ![USDC, USDT].iter().any(|mint| mints.contains(mint))
    {
        return Err(DiscoveryError::Config);
    }
    let client = discovery_client()?;
    let (refs, rank) = if strict {
        (
            DiscoveryConfig {
                // Reported TVL cannot substitute for the finalized SOL depth gate.
                min_liquidity_usd: 0.0,
                min_volume_24h_usd: STRICT_MIN_VOLUME_USD,
                max_pages: MAX_PAGES,
                ..DiscoveryConfig::default()
            },
            MarketQuery::Volume,
        )
    } else {
        (
            DiscoveryConfig {
                max_pages: 1,
                ..DiscoveryConfig::default()
            },
            MarketQuery::Liquidity,
        )
    };
    let wallet_pairs = wallet_base_pairs(&mints);
    let ((raydium, rays), (meteora, mets), (orca, orcas), targeted, official_targeted) = tokio::join!(
        fetch_venue(&client, Venue::Raydium, refs, rank),
        fetch_venue(&client, Venue::Meteora, refs, rank),
        fetch_venue(&client, Venue::Orca, refs, rank),
        async {
            let client = &client;
            stream::iter(mints.iter().copied())
                .then(|mint| async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    mint
                })
                .map(move |mint| async move { (mint, token_rows(client, mint).await) })
                .buffer_unordered(4)
                .collect::<Vec<_>>()
                .await
        },
        async {
            if !strict {
                return Vec::new();
            }
            let (rays, orcas) = tokio::join!(
                fetch_wallet_pairs(&client, Venue::Raydium, &wallet_pairs, refs),
                fetch_wallet_pairs(&client, Venue::Orca, &wallet_pairs, refs),
            );
            vec![rays, orcas]
        },
    );
    let mut failed_mint_lookups = Vec::new();
    let mut reference_prices = Vec::new();
    let mut pools = BTreeMap::<Pubkey, MarketPool>::new();
    for (mint, result) in targeted {
        let rows = match result {
            Ok(rows) => rows,
            Err(_) => {
                failed_mint_lookups.push(mint);
                continue;
            }
        };
        for row in rows {
            let Some(market) = targeted_market(&row, &mints) else {
                continue;
            };
            if stable_sol_edge(market.pair)
                && market.pool.liquidity_usd >= 10_000.0
                && valid_key(&row["baseToken"]["address"]) == Some(WSOL)
                && let Some(price) = number(&row["priceUsd"]).filter(|price| *price > 0.0)
            {
                reference_prices.push((price, market.pool.clone()));
            }
            pools
                .entry(market.pool.address)
                .and_modify(|previous| {
                    if market.pool.volume_24h_usd > previous.pool.volume_24h_usd {
                        *previous = market.clone();
                    }
                })
                .or_insert(market);
        }
    }
    let (sol_usd, sol_usd_reference_pools) = sol_reference(reference_prices).ok_or(
        DiscoveryError::Medium("fewer than three liquid SOL/stable reference prices"),
    )?;
    let mut official_volume = BTreeMap::new();
    let mut wallet_pair_sources = Vec::new();
    let targeted_markets = official_targeted.into_iter().flat_map(|(source, rows)| {
        let endpoint = source.endpoint;
        wallet_pair_sources.push(source);
        rows.into_iter().map(move |market| (market, endpoint))
    });
    let broad_markets = rays.into_iter().chain(mets).chain(orcas).map(|market| {
        let endpoint = market.pool.venue.endpoint();
        (market, endpoint)
    });
    for (market, endpoint) in targeted_markets.chain(broad_markets) {
        if !market.pair.iter().all(|mint| mints.contains(mint)) {
            continue;
        }
        let address = market.pool.address;
        if strict {
            // Either source is sufficient. Keep the existing eligible market
            // row when an additional source does not establish eligible volume.
            if (stable_sol_edge(market.pair) || token_in_base_market(market.pair).is_some())
                && strict_volume(market.pool.volume_24h_usd)
                && !pools
                    .get(&address)
                    .is_some_and(|previous| strict_volume(previous.pool.volume_24h_usd))
            {
                official_volume.insert(address, endpoint);
                pools.insert(address, market);
            }
        } else if stable_sol_edge(market.pair) {
            pools.insert(address, market);
        }
    }
    let (owner_verification, strict_report, evidence, max_pool_seeds) = if strict {
        let verified =
            verify_strict_pools(&mut pools, &official_volume, rpc_endpoint, sol_usd).await?;
        (
            verified.owner_verification,
            Some(verified.report),
            verified.evidence,
            STRICT_POOL_CAP,
        )
    } else {
        let (verified, owners) = verify_targeted_owners(pools, rpc_endpoint).await;
        pools = verified;
        (owners, None, BTreeMap::new(), MEDIUM_POOL_CAP)
    };
    let (pool_seeds, routes, pool_limit_reached) =
        medium_routes(&pools, sol_usd, max_pool_seeds, strict);
    if pool_seeds.is_empty() && strict_report.is_none() {
        return Err(DiscoveryError::Medium(
            "no closed routes with verified DEX owners",
        ));
    }
    let pools = pool_seeds
        .iter()
        .map(|address| medium_pool(&pools[address], sol_usd, evidence.get(address).copied()))
        .collect();
    failed_mint_lookups.sort_unstable();
    Ok(MediumDiscoveryReport {
        sol_usd,
        sol_usd_reference_pools,
        medium_tvl_sol: [MEDIUM_MIN_SOL, MEDIUM_MAX_SOL],
        max_pool_seeds,
        mint_lookups: mints.len(),
        failed_mint_lookups,
        reference_sources: [raydium, meteora, orca],
        wallet_pair_sources,
        owner_verification,
        strict: strict_report,
        pools,
        routes,
        pool_limit_reached,
        pool_seeds,
    })
}

fn best_per_venue(pools: &[DiscoveredPool], low_fee_bridge: bool) -> Vec<&DiscoveredPool> {
    let mut seen = BTreeSet::new();
    pools
        .iter()
        .filter(|pool| {
            (!low_fee_bridge
                || pool
                    .estimated_fee_bps
                    .is_some_and(|fee| (1..=5).contains(&fee)))
                && seen.insert(pool.venue)
        })
        .collect()
}

fn eligible_routes(markets: &BTreeMap<MintPair, Vec<DiscoveredPool>>) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for &mints in markets.keys().filter(|pair| pair.contains(&WSOL)) {
        let token = if mints[0] == WSOL { mints[1] } else { mints[0] };
        let wsol_pools = best_per_venue(&markets[&mints], false);
        if let [first, second, ..] = wsol_pools.as_slice() {
            candidates.push(Candidate::new(&[WSOL, token, WSOL], [*first, *second]));
        }
        for stable in [USDC, USDT].into_iter().filter(|stable| *stable != token) {
            let bridge_pair = ordered_pair(WSOL, stable);
            let middle_pair = ordered_pair(stable, token);
            let (Some(bridge), Some(middle)) =
                (markets.get(&bridge_pair), markets.get(&middle_pair))
            else {
                continue;
            };
            let bridge = best_per_venue(bridge, true);
            let middle = best_per_venue(middle, false);
            let mut best: Option<Candidate> = None;
            for &first in &bridge {
                for &second in &middle {
                    for &third in &wsol_pools {
                        if first.venue == second.venue && second.venue == third.venue {
                            continue;
                        }
                        let route =
                            Candidate::new(&[WSOL, stable, token, WSOL], [first, second, third]);
                        if best
                            .as_ref()
                            .is_none_or(|current| route.ranking(current).is_lt())
                        {
                            best = Some(route);
                        }
                    }
                }
            }
            candidates.extend(best);
        }
    }
    candidates.sort_unstable_by(Candidate::ranking);
    candidates
}

type PairSelection = (bool, bool, BTreeSet<Pubkey>);

fn select_routes(
    candidates: Vec<Candidate>,
    limit: usize,
) -> (BTreeMap<MintPair, PairSelection>, Vec<Triangle>, bool) {
    let mut pairs = BTreeMap::<MintPair, PairSelection>::new();
    let mut triangles = Vec::new();
    let mut limited = false;
    for candidate in candidates {
        let new_edges = candidate
            .edges
            .iter()
            .filter(|edge| !pairs.contains_key(*edge))
            .count();
        if new_edges + pairs.len() > limit {
            limited = true;
            continue;
        }
        if let [first, middle, last] = candidate.pool_path[..] {
            let [wsol, stable, token, _] = candidate.mint_path[..] else {
                unreachable!("three-leg candidate")
            };
            for (edge, pool) in [
                (ordered_pair(wsol, stable), first),
                (ordered_pair(stable, token), middle),
                (ordered_pair(token, wsol), last),
            ] {
                let entry = pairs.entry(edge).or_default();
                entry.1 = true;
                entry.2.insert(pool);
            }
            triangles.push(Triangle {
                mint_path: [wsol, stable, token, wsol],
                pool_path: [first, middle, last],
                bottleneck_liquidity_usd: candidate.score.liquidity,
                bottleneck_volume_24h_usd: candidate.score.volume,
            });
        } else {
            let entry = pairs.entry(candidate.edges[0]).or_default();
            entry.0 = true;
            entry.2.extend(candidate.pool_path);
        }
    }
    (pairs, triangles, limited)
}

fn is_base_mint(mint: Pubkey) -> bool {
    matches!(mint, WSOL | USDC | USDT)
}

pub(super) fn token_in_base_market([first, second]: MintPair) -> Option<Pubkey> {
    match (is_base_mint(first), is_base_mint(second)) {
        (true, false) => Some(second),
        (false, true) => Some(first),
        _ => None,
    }
}

fn include_base_markets(
    markets: &BTreeMap<MintPair, Vec<DiscoveredPool>>,
    selected: &mut BTreeMap<MintPair, PairSelection>,
    limit: usize,
) -> bool {
    let mut pools_per_token = BTreeMap::<Pubkey, usize>::new();
    for (&pair, pools) in markets {
        if let Some(token) = token_in_base_market(pair) {
            *pools_per_token.entry(token).or_default() += pools.len();
        }
    }
    let mut extra: Vec<_> = markets
        .iter()
        .filter(|&(&pair, pools)| {
            !selected.contains_key(&pair)
                && match token_in_base_market(pair) {
                    Some(token) => pools_per_token[&token] >= 2,
                    None => pair.into_iter().all(is_base_mint) && pools.len() >= 2,
                }
        })
        .collect();
    extra.sort_unstable_by(|(first_pair, first), (second_pair, second)| {
        Score::for_pools([&first[0]])
            .descending(Score::for_pools([&second[0]]))
            .then_with(|| first_pair.cmp(second_pair))
    });
    // Keep admitted cycles closed when the catalog cap is reached.
    let spare = limit.saturating_sub(selected.len());
    let limited = extra.len() > spare;
    for (&pair, _) in extra.into_iter().take(spare) {
        selected.entry(pair).or_default();
    }
    limited
}

fn ranked_catalog(
    pools: impl IntoIterator<Item = MarketPool>,
    limit: usize,
) -> (Vec<DiscoveredPair>, Vec<Triangle>, bool, usize) {
    let mut by_address = BTreeMap::<Pubkey, Option<MarketPool>>::new();
    for market in pools {
        by_address
            .entry(market.pool.address)
            .and_modify(|previous| {
                if let Some(existing) = previous {
                    if (existing.pair, existing.pool.venue, existing.pool.dex)
                        != (market.pair, market.pool.venue, market.pool.dex)
                    {
                        *previous = None;
                    } else if Score::for_pools([&market.pool])
                        .descending(Score::for_pools([&existing.pool]))
                        .is_lt()
                    {
                        *existing = market.clone();
                    }
                }
            })
            .or_insert(Some(market));
    }
    let conflicting = by_address.values().filter(|pool| pool.is_none()).count();
    let mut markets = BTreeMap::<MintPair, Vec<DiscoveredPool>>::new();
    for market in by_address.into_values().flatten() {
        markets.entry(market.pair).or_default().push(market.pool);
    }
    let pool_rank = |a: &DiscoveredPool, b: &DiscoveredPool| {
        Score::for_pools([a])
            .descending(Score::for_pools([b]))
            .then_with(|| a.address.cmp(&b.address))
    };
    for group in markets.values_mut() {
        group.sort_unstable_by(pool_rank);
    }
    let (mut selected, triangles, limited) = select_routes(eligible_routes(&markets), limit);
    let market_limit = include_base_markets(&markets, &mut selected, limit);
    let mut pairs: Vec<_> = selected
        .into_iter()
        .map(|(mints, (two_pool, three_pool, required))| {
            let mut venue_counts = BTreeMap::<Venue, usize>::new();
            let mut pools = markets.remove(&mints).unwrap_or_default();
            pools.retain(|pool| {
                let count = venue_counts.entry(pool.venue).or_default();
                *count += 1;
                *count <= MAX_POOLS_PER_VENUE_PER_PAIR || required.contains(&pool.address)
            });
            DiscoveredPair {
                mints,
                two_pool,
                three_pool,
                pools,
            }
        })
        .collect();
    pairs.sort_unstable_by(|a, b| {
        pool_rank(&a.pools[0], &b.pools[0]).then_with(|| a.mints.cmp(&b.mints))
    });
    (pairs, triangles, limited || market_limit, conflicting)
}

fn discovery_client() -> Result<Client, DiscoveryError> {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "solana-arb-rust-discovery/",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| DiscoveryError::Client)
}

pub async fn discover(config: DiscoveryConfig) -> Result<DiscoveryReport, DiscoveryError> {
    if !config.min_liquidity_usd.is_finite()
        || config.min_liquidity_usd < 0.0
        || !config.min_volume_24h_usd.is_finite()
        || config.min_volume_24h_usd < 0.0
        || !(1..=MAX_PAGES).contains(&config.max_pages)
        || !(1..=MAX_PAGE_SIZE).contains(&config.page_size)
    {
        return Err(DiscoveryError::Config);
    }
    let client = discovery_client()?;
    let ((raydium, rays), (meteora, mets), (orca, orcas), (pumpswap, pumps)) = tokio::join!(
        fetch_venue(&client, Venue::Raydium, config, MarketQuery::Liquidity),
        fetch_venue(&client, Venue::Meteora, config, MarketQuery::Liquidity),
        fetch_venue(&client, Venue::Orca, config, MarketQuery::Liquidity),
        fetch_pumpswap(&client, config),
    );
    let (pairs, triangles, pair_limit_reached, conflicting_pool_addresses) = ranked_catalog(
        rays.into_iter().chain(mets).chain(orcas).chain(pumps),
        MAX_PAIRS,
    );
    let pool_seeds = pairs
        .iter()
        .flat_map(|pair| pair.pools.iter().map(|pool| pool.address))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(DiscoveryReport {
        config,
        sources: [raydium, meteora, orca, pumpswap],
        pairs,
        triangles,
        pool_seeds,
        pair_limit_reached,
        conflicting_pool_addresses,
    })
}


