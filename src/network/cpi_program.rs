use sha2::{Digest, Sha256};
use solana_pubkey::pubkey;

use crate::{config::CpiRouterSettings, state::Pubkey};

use super::{
    NetworkError,
    maintenance::{self, SetupSnapshot},
    rpc::Rpc,
};

const LOADER: Pubkey = pubkey!("BPFLoaderUpgradeab1e11111111111111111111111");
const PROGRAMDATA_HEADER: usize = 45;

pub(super) async fn verify(
    rpc: &Rpc,
    router: CpiRouterSettings,
    payer: Pubkey,
    alts: impl Iterator<Item = Pubkey>,
) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    let programdata = Pubkey::find_program_address(&[router.program.as_ref()], &LOADER).0;
    let keys: Vec<_> = [router.program, programdata]
        .into_iter()
        .chain(alts)
        .collect();
    let read = rpc.get_multiple_accounts(&keys, None).await?;
    let snapshot = SetupSnapshot::from_rpc(read.slot, &keys, read.rows)?;
    verify_snapshot(&snapshot, &keys, router, payer)?;
    Ok(read.slot)
}

fn verify_snapshot(
    snapshot: &SetupSnapshot,
    keys: &[Pubkey],
    router: CpiRouterSettings,
    payer: Pubkey,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let program = snapshot.observed(&keys[0])?.ok_or(NetworkError::Config(
        "configured CPI program is missing at finalized commitment",
    ))?;
    if program.owner != LOADER
        || !program.executable
        || program.data.len() != 36
        || !program.data.starts_with(&2u32.to_le_bytes())
        || program.data[4..] != *keys[1].as_ref()
    {
        return Err(NetworkError::Config("invalid CPI loader-v3 program account").into());
    }
    let data = snapshot.observed(&keys[1])?.ok_or(NetworkError::Config(
        "configured CPI ProgramData is missing at finalized commitment",
    ))?;
    if data.owner != LOADER
        || data.executable
        || data.data.len() <= PROGRAMDATA_HEADER
        || !data.data.starts_with(&3u32.to_le_bytes())
        || data.data[12] != 1
        || data.data[13..PROGRAMDATA_HEADER] != *payer.as_ref()
    {
        return Err(NetworkError::Config("invalid CPI ProgramData or upgrade authority").into());
    }
    let elf = &data.data[PROGRAMDATA_HEADER..];
    let elf_sha256: [u8; 32] = Sha256::digest(elf).into();
    if !elf.starts_with(b"\x7fELF") || elf_sha256 != router.elf_sha256 {
        return Err(
            NetworkError::Config("deployed CPI ELF SHA-256 differs from configuration").into(),
        );
    }
    let mut found = false;
    for &table in &keys[2..] {
        let table = maintenance::lookup_table_status(snapshot, table, payer)?.ok_or(
            NetworkError::Config("configured CPI lookup table is missing"),
        )?;
        found |= table.active_addresses().contains(&router.program);
    }
    if !found {
        return Err(NetworkError::Config(
            "CPI program is absent from the active lookup table addresses",
        )
        .into());
    }
    Ok(())
}
