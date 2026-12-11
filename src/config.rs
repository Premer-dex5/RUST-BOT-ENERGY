use std::{
    borrow::Cow,
    env, fs,
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::{
    network::{
        NetworkError,
        laserstream::{self, StreamConfig, StreamProvider},
        rpc::Rpc,
        sender::{Sender, SenderMode, SenderProvider},
        shreds::ShredsConfig,
    },
    router::{
        fees::FeePolicy,
        optimizer::{InputPolicy, MAX_TRANSIT_HAIRCUT_BPS, Optimizer},
    },
    state::Pubkey,
    tx::builder::DEFAULT_MAX_HOT_PATH,
};

const DEFAULT_BLOCKHASH_REFRESH_MS: u64 = 2_000;
const DEFAULT_BANK_REFRESH_MS: u64 = 4_500;
const MAX_CPI_HOT_PATH: Duration = Duration::from_millis(35);
pub(crate) const DEFAULT_PUMP_PROGRAM_ACCOUNTS_RPS: NonZeroU32 = NonZeroU32::MIN;

fn default_pump_program_accounts_rps() -> NonZeroU32 {
    DEFAULT_PUMP_PROGRAM_ACCOUNTS_RPS
}

fn default_blockhash_refresh_ms() -> u64 {
    DEFAULT_BLOCKHASH_REFRESH_MS
}

fn default_bank_refresh_ms() -> u64 {
    DEFAULT_BANK_REFRESH_MS
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    license_key: String,
    dry_run: bool,
    target_window_seconds: Option<NonZeroU64>,
    network: Network,
    wallet: Wallet,
    routing: Routing,
    fees: Fees,
    #[serde(default)]
    sender: SenderConfig,
    shreds: Option<ShredsConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Network {
    rpc_url_env: String,
    #[serde(default)]
    stream_provider: StreamProvider,
    #[serde(alias = "laserstream_key_env")]
    stream_key_env: String,
    #[serde(alias = "laserstream_endpoint")]
    stream_endpoint: Option<String>,
    stream_endpoint_env: Option<String>,
    index_refresh_seconds: u64,
    #[serde(default = "default_blockhash_refresh_ms")]
    blockhash_refresh_ms: u64,
    #[serde(default = "default_bank_refresh_ms")]
    bank_refresh_ms: u64,
    #[serde(default = "default_pump_program_accounts_rps")]
    pump_program_accounts_rps: NonZeroU32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wallet {
    payer: String,
    native_reserve_lamports: u64,
    alt: String,
    #[serde(default)]
    additional_alts: Vec<String>,
    keypair_path_env: Option<String>,
}

#[derive(Deserialize)]
#[serde(try_from = "SenderConfigFile")]
pub struct SenderConfig {
    pub provider: SenderProvider,
    pub endpoint: String,
    pub endpoint_env: Option<String>,
    pub api_key_env: String,
    pub swqos_only: bool,
    pub parallel_triton_rpc: bool,
    pub max_hot_path: Duration,
    pub max_shred_hot_path: Duration,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SenderConfigFile {
    provider: Option<SenderProvider>,
    endpoint: String,
    endpoint_env: Option<String>,
    api_key_env: String,
    swqos_only: Option<bool>,
    parallel_triton_rpc: bool,
    max_hot_path_ms: Option<f64>,
    max_shred_hot_path_ms: Option<f64>,
}

fn hot_path_limit(ms: f64, field: &str) -> Result<Duration, String> {
    if !(0.001..=400.0).contains(&ms) {
        return Err(format!("{field} must be between 0.001 and 400 ms"));
    }
    Ok(Duration::from_secs_f64(ms / 1_000.0))
}

impl TryFrom<SenderConfigFile> for SenderConfig {
    type Error = String;

    fn try_from(file: SenderConfigFile) -> Result<Self, Self::Error> {
        let max_hot_path = file
            .max_hot_path_ms
            .map(|ms| hot_path_limit(ms, "max_hot_path_ms"))
            .transpose()?
            .unwrap_or(DEFAULT_MAX_HOT_PATH);
        let max_shred_hot_path = file
            .max_shred_hot_path_ms
            .map(|ms| hot_path_limit(ms, "max_shred_hot_path_ms"))
            .transpose()?
            .unwrap_or(max_hot_path);
        Ok(Self {
            provider: file.provider.unwrap_or(SenderProvider::Helius),
            endpoint: file.endpoint,
            endpoint_env: file.endpoint_env,
            api_key_env: file.api_key_env,
            swqos_only: file.swqos_only.unwrap_or(true),
            parallel_triton_rpc: file.parallel_triton_rpc,
            max_hot_path,
            max_shred_hot_path,
        })
    }
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self::try_from(SenderConfigFile::default()).expect("default sender config is valid")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routing {
    pool_seeds: Vec<String>,
    active_pairs: Vec<[String; 2]>,
    max_active_pools: Option<usize>,
    max_discovery_swap_fee_bps: Option<u16>,
    min_sol_depth_lamports: u64,
    min_amount_in_lamports: u64,
    min_spot_edge_bps: u16,
    #[serde(default)]
    min_gross_profit_lamports: u64,
    max_gross_profit_lamports: Option<u64>,
    #[serde(default)]
    two_pool_excluded_mints: Vec<String>,
    min_net_profit_lamports: u64,
    #[serde(default)]
    transit_haircut_bps: u16,
    #[serde(default)]
    stablecoin_bridges_only: bool,
    cpi_router_program: Option<String>,
    cpi_router_elf_sha256: Option<String>,
    max_trade_input_lamports: Option<u64>,
    max_session_revert_loss_lamports: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fees {
    priority_micro_lamports: u64,
    tip_share_bps: u16,
    min_tip_lamports: u64,
    max_tip_lamports: u64,
}

pub struct Settings {
    pub dry_run: bool,
    pub target_window: Option<Duration>,
    pub stream: StreamConfig,
    pub rpc_endpoint: String,
    pub index_refresh: Duration,
    pub pump_program_accounts_rps: NonZeroU32,
    pub blockhash_interval: Duration,
    pub bank_refresh_interval: Duration,
    pub payer: Pubkey,
    pub native_reserve_lamports: u64,
    pub alt: Option<Pubkey>,
    pub additional_alts: Vec<Pubkey>,
    pub pool_seeds: Vec<Pubkey>,
    pub active_pairs: Vec<[Pubkey; 2]>,
    pub max_active_pools: Option<usize>,
    pub max_discovery_swap_fee_bps: Option<u16>,
    pub min_sol_depth_lamports: u64,
    pub stablecoin_bridges_only: bool,
    pub two_pool_excluded_mints: Vec<Pubkey>,
    pub live_limits: Option<LiveLimits>,
    pub optimizer: Optimizer,
    pub input_policy: InputPolicy,
    pub cpi_router: Option<CpiRouterSettings>,
    pub sender: SenderConfig,
    pub shreds: Option<ShredsConfig>,
    keypair_path_env: Option<String>,
}

#[derive(Clone, Copy)]
pub struct CpiRouterSettings {
    pub program: Pubkey,
    pub elf_sha256: [u8; 32],
}

fn cpi_router(
    routing: &Routing,
    sender: &SenderConfig,
) -> Result<Option<CpiRouterSettings>, NetworkError> {
    match (&routing.cpi_router_program, &routing.cpi_router_elf_sha256) {
        (None, None) => Ok(None),
        (Some(program), Some(hash))
            if routing.transit_haircut_bps == 0
                && sender.max_hot_path <= MAX_CPI_HOT_PATH
                && hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            let mut elf_sha256 = [0; 32];
            for (index, byte) in elf_sha256.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hash[index * 2..index * 2 + 2], 16)
                    .map_err(|_| NetworkError::Config("invalid CPI ELF SHA-256"))?;
            }
            Ok(Some(CpiRouterSettings {
                program: address(program)?,
                elf_sha256,
            }))
        }
        _ => Err(NetworkError::Config(
            "CPI requires a program and ELF SHA-256, zero transit haircut and at most 35 ms to POST",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LiveLimits {
    pub max_trade_input_lamports: u64,
    pub max_session_revert_loss_lamports: u64,
}

fn live_limits(dry_run: bool, routing: &Routing) -> Result<Option<LiveLimits>, NetworkError> {
    match (
        routing.max_trade_input_lamports,
        routing.max_session_revert_loss_lamports,
    ) {
        (None, None) if dry_run => Ok(None),
        (Some(input), Some(loss))
            if input > 0 && input >= routing.min_amount_in_lamports && loss > 0 =>
        {
            Ok(Some(LiveLimits {
                max_trade_input_lamports: input,
                max_session_revert_loss_lamports: loss,
            }))
        }
        _ => Err(NetworkError::Config(
            "configure both positive live limits and a trade cap at least as large as the minimum input",
        )),
    }
}

fn address(value: &str) -> Result<Pubkey, NetworkError> {
    let address: Pubkey = value
        .parse()
        .map_err(|_| NetworkError::Config("invalid public address"))?;
    if address == Pubkey::default() {
        return Err(NetworkError::Config("zero public address"));
    }
    Ok(address)
}

fn optional_from_environment(name: &str) -> Result<Option<String>, NetworkError> {
    let valid_name = !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_');
    if !valid_name {
        return Err(NetworkError::Config("invalid environment variable name"));
    }
    Ok(env::var(name).ok().filter(|value| !value.trim().is_empty()))
}

fn setting_from_environment(name: &str, description: &'static str) -> Result<String, NetworkError> {
    optional_from_environment(name)?.ok_or(NetworkError::Config(description))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    Normal,
    Probe,
    Live,
    ProviderCheck,
    LicenseCheck,
}

impl Settings {
    pub fn from_path(path: &Path) -> Result<Self, NetworkError> {
        Self::read_path(path, ReadMode::Normal)
    }

    pub fn from_path_for_probe(path: &Path) -> Result<Self, NetworkError> {
        Self::read_path(path, ReadMode::Probe)
    }

    /// Validate the local credential before opening any vendor connection or wallet.
    pub fn from_live_path(path: &Path) -> Result<Self, NetworkError> {
        Self::read_path(path, ReadMode::Live)
    }

    /// Parse the same wallet, seed list, routing limits and fee policy as the engine.
    /// No configured RPC, keypair, market data, sender or trading task is started.
    pub fn activate_onchain(path: &Path) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let config = Self::read_path(path, ReadMode::LicenseCheck)?;
        let mut report = crate::tx::builder::configure_onchain_license(config.payer)?;
        report["mode"] = "configured_dry_run".into();
        report["pool_seeds"] = config.pool_seeds.len().into();
        report["min_input"] = config.optimizer.min_amount_in.into();
        report["network_connections_to_trading_services"] = 0.into();
        report["trading_started"] = false.into();
        Ok(report)
    }

    fn read_path(path: &Path, mode: ReadMode) -> Result<Self, NetworkError> {
        let contents = fs::read_to_string(path)
            .map_err(|_| NetworkError::Config("cannot read config file"))?;
        let file: FileConfig =
            toml::from_str(&contents).map_err(|_| NetworkError::Config("invalid config TOML"))?;
        let FileConfig {
            license_key,
            dry_run,
            target_window_seconds,
            network,
            wallet,
            routing,
            fees,
            sender,
            shreds,
        } = file;
        // The offline check exercises live provider rules even for a dry-run template.
        // Its settings are private to the check and cannot be passed to the engine.
        let dry_run = dry_run && mode != ReadMode::ProviderCheck;
        if mode == ReadMode::LicenseCheck && (!dry_run || license_key != crate::tx::builder::CHAIN_MARKER) {
            return Err(NetworkError::Config("Expected dry_run and matching on-chain license profile"));
        }
        if mode == ReadMode::Live {
            let actual = wallet.payer.parse().unwrap_or_default();
            crate::tx::builder::configure_live_license(license_key, actual)
                .map_err(|_| NetworkError::Config("LicenseInvalidOrMismatchedWallet"))?;
        }
        if let Some(shreds) = shreds
            && (shreds.bind_addr.port() == 0
                || shreds.bind_addr.is_ipv4() != shreds.source_ip.is_ipv4()
                || shreds.source_ip.is_unspecified()
                || shreds.source_ip.is_multicast())
        {
            return Err(NetworkError::Config(
                "invalid ShredStream UDP bind or source",
            ));
        }
        let live_limits = live_limits(dry_run, &routing)?;
        let payer = if matches!(mode, ReadMode::Probe | ReadMode::ProviderCheck) && wallet.payer.is_empty() {
            Pubkey::default()
        } else {
            address(&wallet.payer)?
        };
        let alt = (!wallet.alt.is_empty())
            .then(|| address(&wallet.alt))
            .transpose()?;
        let additional_alts = wallet
            .additional_alts
            .iter()
            .map(|table| address(table))
            .collect::<Result<Vec<_>, _>>()?;
        let all_alts = alt.iter().chain(&additional_alts);
        if (alt.is_none() && !additional_alts.is_empty())
            || additional_alts.len() >= crate::tx::builder::MAX_LOOKUP_TABLES
            || all_alts.collect::<std::collections::BTreeSet<_>>().len()
                != usize::from(alt.is_some()) + additional_alts.len()
        {
            return Err(NetworkError::Config(
                "configure at most four distinct lookup tables with a primary ALT",
            ));
        }
        let pool_seeds = routing
            .pool_seeds
            .iter()
            .map(|seed| address(seed))
            .collect::<Result<Vec<_>, _>>()?;
        let active_pairs = routing
            .active_pairs
            .iter()
            .map(|[a, b]| {
                let pair = [address(a)?, address(b)?];
                if pair[0] == pair[1] {
                    return Err(NetworkError::Config(
                        "active pair must have two distinct mints",
                    ));
                }
                Ok(pair)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if pool_seeds.is_empty() && active_pairs.is_empty() {
            return Err(NetworkError::Config("configure seed pools or active pairs"));
        }
        if routing.transit_haircut_bps > MAX_TRANSIT_HAIRCUT_BPS {
            return Err(NetworkError::Config(
                "transit_haircut_bps must be below 10000",
            ));
        }
        if routing
            .max_gross_profit_lamports
            .is_some_and(|max| max < routing.min_gross_profit_lamports)
        {
            return Err(NetworkError::Config(
                "maximum gross profit is below the minimum",
            ));
        }
        let two_pool_excluded_mints = routing
            .two_pool_excluded_mints
            .iter()
            .map(|mint| address(mint))
            .collect::<Result<Vec<_>, _>>()?;
        let cpi_router = cpi_router(&routing, &sender)?;
        if shreds.is_some()
            && !dry_run
            && (cpi_router.is_none()
                || network.stream_provider != StreamProvider::Triton
                || sender.provider != SenderProvider::JitoFrankfurt)
        {
            return Err(NetworkError::Config(
                "live ShredStream needs Triton gRPC, Jito Frankfurt, and a verified CPI router",
            ));
        }
        if !(180..=300).contains(&network.index_refresh_seconds)
            || !(250..=5_000).contains(&network.blockhash_refresh_ms)
            || routing.min_amount_in_lamports == 0
            || fees.tip_share_bps > 10_000
            || fees.min_tip_lamports > fees.max_tip_lamports
        {
            return Err(NetworkError::Config(
                "invalid refresh interval, input, or fee limits",
            ));
        }
        if network.bank_refresh_ms < 1_000 {
            return Err(NetworkError::Config(
                "bank refresh interval must be at least 1000 ms",
            ));
        }
        if routing.max_active_pools.is_some_and(|max| max < 2) {
            return Err(NetworkError::Config(
                "active pool cap must allow at least two pools",
            ));
        }
        if routing
            .max_discovery_swap_fee_bps
            .is_some_and(|max| !(1..=10_000).contains(&max))
        {
            return Err(NetworkError::Config(
                "max_discovery_swap_fee_bps must be between 1 and 10000",
            ));
        }
        let (rpc_endpoint, api_key, endpoint) = if mode == ReadMode::LicenseCheck {
            (String::new(), String::new(), String::new())
        } else {
            let rpc_endpoint = setting_from_environment(
                &network.rpc_url_env,
                "RPC URL is missing from the environment",
            )?;
            let api_key = setting_from_environment(
                &network.stream_key_env,
                "gRPC token is missing from the environment",
            )?;
            let endpoint = match (network.stream_endpoint, network.stream_endpoint_env) {
                (Some(endpoint), None) => endpoint,
                (None, Some(name)) => {
                    setting_from_environment(&name, "gRPC endpoint is missing from the environment")?
                }
                _ => return Err(NetworkError::Config("configure one gRPC endpoint source")),
            };
            (rpc_endpoint, api_key, endpoint)
        };
        let stream = StreamConfig {
            endpoint,
            api_key,
            provider: network.stream_provider,
        };
        let (tip_share_bps, min_tip_lamports, max_tip_lamports) =
            if sender.provider == SenderProvider::TritonJet {
                (0, 0, 0)
            } else {
                (
                    fees.tip_share_bps,
                    fees.min_tip_lamports,
                    fees.max_tip_lamports,
                )
            };
        if sender.parallel_triton_rpc
            && (sender.provider != SenderProvider::JitoFrankfurt
                || network.stream_provider != StreamProvider::Triton)
        {
            return Err(NetworkError::Config(
                "parallel Triton RPC requires Jito Frankfurt and Triton configuration",
            ));
        }
        let optimizer = Optimizer {
            min_amount_in: routing.min_amount_in_lamports,
            min_spot_edge_bps: routing.min_spot_edge_bps,
            min_gross_profit_lamports: routing.min_gross_profit_lamports,
            max_gross_profit_lamports: routing.max_gross_profit_lamports,
            transit_haircut_bps: routing.transit_haircut_bps,
            fees: FeePolicy {
                priority_micro_lamports: fees.priority_micro_lamports,
                min_net_profit_lamports: routing.min_net_profit_lamports,
                tip_share_bps,
                min_tip_lamports,
                max_tip_lamports,
            },
        };
        Ok(Self {
            dry_run,
            target_window: target_window_seconds.map(|seconds| Duration::from_secs(seconds.get())),
            stream,
            rpc_endpoint,
            index_refresh: Duration::from_secs(network.index_refresh_seconds),
            pump_program_accounts_rps: network.pump_program_accounts_rps,
            blockhash_interval: Duration::from_millis(network.blockhash_refresh_ms),
            bank_refresh_interval: Duration::from_millis(network.bank_refresh_ms),
            payer,
            native_reserve_lamports: wallet.native_reserve_lamports,
            alt,
            additional_alts,
            pool_seeds,
            active_pairs,
            max_active_pools: routing.max_active_pools,
            max_discovery_swap_fee_bps: routing.max_discovery_swap_fee_bps,
            min_sol_depth_lamports: routing.min_sol_depth_lamports,
            stablecoin_bridges_only: routing.stablecoin_bridges_only,
            two_pool_excluded_mints,
            live_limits,
            optimizer,
            input_policy: InputPolicy::DefaultOptimizer,
            cpi_router,
            sender,
            shreds,
            keypair_path_env: wallet.keypair_path_env,
        })
    }

    /// Check only local configuration and client construction. No wallet or remote calls.
    pub fn check_provider_profile(
        path: &Path,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let settings = Self::read_path(path, ReadMode::ProviderCheck)?;
        laserstream::validate_config(&settings.stream)?;
        let rpc = Rpc::new(&settings.rpc_endpoint)?;
        if settings.sender.parallel_triton_rpc {
            rpc.validate_triton_trade_endpoint()?;
        }
        let _sender = settings.prepare_sender()?;
        let provider = settings.sender.provider;
        let mode = settings.sender_mode();
        Ok(serde_json::json!({
            "status": "ok",
            "scope": "offline_provider_config",
            "stream_provider": settings.stream.provider,
            "sender_provider": provider,
            "helius_sender_mode": (provider == SenderProvider::Helius).then_some(mode),
            "provider_min_tip_lamports": provider.minimum_tip_lamports(mode),
            "effective_min_tip_lamports": settings.optimizer.fees.min_tip_lamports,
            "effective_max_tip_lamports": settings.optimizer.fees.max_tip_lamports,
            "parallel_triton_rpc": settings.sender.parallel_triton_rpc,
            "shreds": settings.shreds.is_some(),
            "network_requests": 0,
            "submitted": 0,
            "not_checked": [
                "endpoint_ownership_and_connectivity", "credentials_and_plan_entitlements",
                "stream_replay_and_health", "wallet_and_license", "onchain_router_and_accounts",
                "delivery_and_profitability"
            ]
        }))
    }

    fn sender_mode(&self) -> SenderMode {
        if self.sender.swqos_only {
            SenderMode::SwqosOnly
        } else {
            SenderMode::Max
        }
    }

    pub(crate) fn prepare_sender(
        &self,
    ) -> Result<Sender, Box<dyn std::error::Error + Send + Sync>> {
        let provider = self.sender.provider;
        let mode = self.sender_mode();
        if self.optimizer.fees.min_tip_lamports < provider.minimum_tip_lamports(mode)
            || self.optimizer.fees.priority_micro_lamports == 0
        {
            return Err("Sender requires a nonzero priority price and a tip floor at least equal to its mode minimum".into());
        }
        let key = self.sender_key()?;
        let endpoint = self.sender_endpoint()?;
        Ok(Sender::new_for_provider(
            self.dry_run,
            provider,
            &endpoint,
            key.as_deref(),
            mode,
        )?)
    }

    pub fn engine_keypair_path(&self) -> Result<PathBuf, NetworkError> {
        let variable = self
            .keypair_path_env
            .as_deref()
            .ok_or(NetworkError::Config(
                "engine requires wallet.keypair_path_env",
            ))?;
        Ok(setting_from_environment(
            variable,
            "engine keypair path is missing from the environment",
        )?
        .into())
    }

    pub fn sender_key(&self) -> Result<Option<String>, NetworkError> {
        if self.dry_run {
            return Ok(None);
        }
        let name = match (self.sender.api_key_env.as_str(), self.sender.provider) {
            ("", SenderProvider::Helius) => "SOLANA_ARB_SENDER_KEY",
            ("", SenderProvider::TritonJet) => "SOLANA_ARB_TRITON_GRPC_TOKEN",
            ("", SenderProvider::JitoFrankfurt) => return Ok(None),
            (name, _) => name,
        };
        setting_from_environment(name, "Sender project key is missing from the environment").map(Some)
    }

    pub fn sender_endpoint(&self) -> Result<Cow<'_, str>, NetworkError> {
        let sender = &self.sender;
        if self.dry_run {
            return Ok(Cow::Borrowed(""));
        }
        match (sender.endpoint.as_str(), sender.endpoint_env.as_deref()) {
            ("", Some(name)) => {
                setting_from_environment(name, "sender endpoint is missing from the environment")
                    .map(Cow::Owned)
            }
            ("", None) => match sender.provider {
                SenderProvider::Helius => Ok(Cow::Borrowed("https://beta.helius-rpc.com/fast")),
                SenderProvider::JitoFrankfurt => Ok(Cow::Borrowed(
                    "https://frankfurt.mainnet.block-engine.jito.wtf/api/v1/transactions",
                )),
                SenderProvider::TritonJet => {
                    Err(NetworkError::Config("configure the Triton Jet endpoint"))
                }
            },
            (endpoint, None) => Ok(Cow::Borrowed(endpoint)),
            (_, Some(_)) => Err(NetworkError::Config("configure one sender endpoint source")),
        }
    }
}


