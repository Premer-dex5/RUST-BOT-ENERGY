use std::{env, path::Path, process::ExitCode, time::Duration};
use solana_arb_rust::{config::Settings, network::engine};
mod dashboard;
mod probe;
type AnyError = Box<dyn std::error::Error + Send + Sync>;
const USAGE: &str = "usage: solana-arb-rust --version | --check-config [config.toml] | --probe [seconds] | --live [config.toml [seconds]]";

async fn run() -> Result<(), AnyError> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "--help" || cmd == "-h" => { println!("{USAGE}"); Ok(()) }
        [cmd, rest @ ..] if cmd == "--check-config" && rest.len() <= 1 => {
            let config = rest.first().map_or("config.toml", String::as_str);
            println!("{}", Settings::check_provider_profile(Path::new(config))?);
            Ok(())
        }
        [cmd] if cmd == "--probe" => probe::run(60).await,
        [cmd, seconds] if cmd == "--probe" => probe::run(seconds.parse()?).await,
        [cmd, rest @ ..] if cmd == "--live" && rest.len() <= 2 => {
            let config = rest.first().map_or("config.toml", String::as_str);
            let settings = Settings::from_live_path(Path::new(config))?;
            if settings.dry_run || settings.cpi_router.is_none() {
                return Err("live requires dry_run=false and a configured personal CPI router".into());
            }
            let seconds = rest.get(1).map(|s| s.parse::<u64>()).transpose()?
                .or_else(|| settings.target_window.map(|w| w.as_secs()))
                .ok_or("set target_window_seconds or pass a duration")?;
            if seconds == 0 { return Err("duration must be positive".into()); }
            engine::run(settings, Duration::from_secs(seconds), true).await
        }
        [cmd] if cmd == "--version" => { println!("solana-arb-pro {}", env!("CARGO_PKG_VERSION")); Ok(()) }
        _ => Err(USAGE.into()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(error) = run().await {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
