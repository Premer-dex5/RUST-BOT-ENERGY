//! Standalone mainnet WSOL, ATA and ALT preparation.

use std::{env, path::PathBuf, process::ExitCode};

use solana_arb_rust::network::wallet_prepare::{PrepareOptions, prepare_wallet};

const USAGE: &str = "prepare_wallet [--config config.toml] [--wsol-lamports 150000000] [--alt-count 1..4] [--alt-only] [--execute [--keypair /etc/solana-arb-pro/live-keypair.json]]
Without --execute: quote from finalized RPC reads. Do not read the keypair.
--wsol-lamports sets a target WSOL balance. Only the shortfall is wrapped.
--alt-only requires all catalog ATAs and the target WSOL to be already ready.
--execute sends only budget-checked WSOL, ATA and ALT maintenance transactions.";

fn args() -> Result<Option<PrepareOptions>, &'static str> {
    let mut args = env::args().skip(1);
    let mut options = PrepareOptions {
        config: PathBuf::from("config.toml"),
        keypair: PathBuf::from("/etc/solana-arb-pro/live-keypair.json"),
        wsol_target: 150_000_000,
        alt_count: 4,
        alt_only: false,
        execute: false,
    };
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--help" | "-h" => return Ok(None),
            "--config" => options.config = args.next().ok_or("--config requires a path")?.into(),
            "--keypair" => options.keypair = args.next().ok_or("--keypair requires a path")?.into(),
            "--wsol-lamports" => {
                options.wsol_target = args
                    .next()
                    .ok_or("--wsol-lamports requires an integer")?
                    .parse()
                    .map_err(|_| "invalid --wsol-lamports value")?;
            }
            "--execute" => options.execute = true,
            "--alt-only" => options.alt_only = true,
            "--alt-count" => {
                options.alt_count = args
                    .next()
                    .ok_or("--alt-count requires an integer")?
                    .parse()
                    .map_err(|_| "invalid --alt-count value")?;
            }
            _ => return Err("unrecognized option"),
        }
    }
    Ok(Some(options))
}

#[tokio::main]
async fn main() -> ExitCode {
    match args() {
        Ok(Some(options)) => match prepare_wallet(options).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        },
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
