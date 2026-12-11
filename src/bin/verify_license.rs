//! Verify a purchased perpetual license with the same core used by the live signer.
use std::{env, io::{self, Read}, process::ExitCode};

use arb_core::{state::Pubkey, tx::builder::{CHAIN_MARKER, configure_live_license, configure_onchain_license}};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

fn verify() -> Result<(), &'static str> {
    let mut args = env::args().skip(1);
    let address = args.next().ok_or("Usage: verify_license PUBLIC_PAYER < license.token")?;
    if args.next().is_some() {
        return Err("Usage: verify_license PUBLIC_PAYER < license.token");
    }
    let payer: Pubkey = address.parse().map_err(|_| "Invalid public payer")?;
    if payer == Pubkey::default() {
        return Err("Invalid public payer");
    }
    let mut token = String::new();
    io::stdin().take(256).read_to_string(&mut token).map_err(|_| "Cannot read license")?;
    if token.len() >= 256 {
        return Err("Invalid license length");
    }
    let token = token.trim_end_matches(['\r', '\n']);
    if token == CHAIN_MARKER {
        println!("{}", configure_onchain_license(payer)?);
        return Ok(());
    }
    let payload = token.strip_prefix("arb1.").ok_or("Invalid license format")?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| "Invalid license encoding")?;
    if bytes.len() != 105 || bytes[32..40] != [0; 8] || bytes[40] != 1 {
        return Err("Expected perpetual tier 1 license");
    }
    configure_live_license(token.to_owned(), payer)
        .map_err(|_| "Core rejected issuer signature or payer")?;
    println!("License verified by the packaged core (perpetual, tier 1).");
    Ok(())
}

fn main() -> ExitCode {
    match verify() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
