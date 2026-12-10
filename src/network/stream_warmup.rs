//! Finalized RPC observations for stream startup, reconnect, or new pages.
//! Each batch has its own context. A warmup is an input to replay, never a bank.
//! https://solana.com/developers/docs/rpc/http/getmultipleaccounts

use std::{collections::BTreeMap, future::Future, time::Instant};

use futures_util::{StreamExt, TryStreamExt, stream};
use serde::Serialize;

use crate::state::{AccountVersion, Pubkey};

use super::{
    NetworkError,
    rpc::{ACCOUNT_BATCH_LIMIT, AccountRead, Rpc},
};

const MAX_IN_FLIGHT: usize = 3;
const RPC_METHOD: &str = "getMultipleAccounts";

#[derive(Debug, Serialize)]
pub(crate) struct WarmupBatch {
    pub context_slot: u64,
    pub accounts: usize,
    pub missing: usize,
    pub elapsed_ms: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct WarmupProfile {
    pub accounts_requested: usize,
    pub accounts_missing: usize,
    /// Starting replay later can miss writes after the oldest response.
    pub min_context_slot: Option<u64>,
    /// Close a replayed stream bank past every response before using the cache.
    pub max_context_slot: Option<u64>,
    pub elapsed_ms: f64,
    /// Request order, independently of response completion order.
    pub batches: Vec<WarmupBatch>,
}

pub(crate) struct WarmSnapshot {
    /// Each row keeps its response context slot, including observed nulls.
    /// RPC does not supply a Geyser write version or a bank id.
    pub accounts: BTreeMap<Pubkey, AccountVersion>,
    pub profile: WarmupProfile,
}

pub(crate) async fn read_snapshot(
    rpc: &Rpc,
    addresses: &[Pubkey],
    min_context_slot: Option<u64>,
) -> Result<WarmSnapshot, NetworkError> {
    read_batched(addresses, min_context_slot, |keys, min| async move {
        let response = rpc.get_multiple_accounts(&keys, min).await;
        (keys, response)
    })
    .await
}

async fn read_batched<Read>(
    addresses: &[Pubkey],
    min_context_slot: Option<u64>,
    read: impl Fn(Vec<Pubkey>, Option<u64>) -> Read,
) -> Result<WarmSnapshot, NetworkError>
where
    Read: Future<Output = (Vec<Pubkey>, Result<AccountRead, NetworkError>)>,
{
    let start = Instant::now();
    let mut keys = addresses.to_vec();
    keys.sort_unstable();
    keys.dedup();
    let read = &read;
    let batches: Vec<_> = keys
        .chunks(ACCOUNT_BATCH_LIMIT)
        .map(<[_]>::to_vec)
        .collect();
    let mut completed: Vec<_> = stream::iter(batches.into_iter().enumerate())
        .map(|(batch, keys)| async move {
            let started = Instant::now();
            let (addresses, response) = read(keys.to_vec(), min_context_slot).await;
            let response = response?;
            if addresses != keys
                || response.rows.len() != keys.len()
                || min_context_slot.is_some_and(|minimum| response.slot < minimum)
            {
                return Err(NetworkError::Response(RPC_METHOD));
            }
            let profile = WarmupBatch {
                context_slot: response.slot,
                accounts: keys.len(),
                missing: response.rows.iter().filter(|row| row.is_none()).count(),
                elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
            };
            Ok((batch, addresses, response, profile))
        })
        .buffer_unordered(MAX_IN_FLIGHT)
        .try_collect()
        .await?;
    completed.sort_unstable_by_key(|(batch, ..)| *batch);
    let mut accounts = BTreeMap::new();
    let mut batches = Vec::with_capacity(completed.len());
    for (_, addresses, read, profile) in completed {
        accounts.extend(addresses.into_iter().zip(read.rows).map(|(key, account)| {
            (
                key,
                AccountVersion {
                    slot: read.slot,
                    write_version: None,
                    account,
                },
            )
        }));
        batches.push(profile);
    }
    let profile = WarmupProfile {
        accounts_requested: keys.len(),
        accounts_missing: batches.iter().map(|batch| batch.missing).sum(),
        min_context_slot: batches.iter().map(|batch| batch.context_slot).min(),
        max_context_slot: batches.iter().map(|batch| batch.context_slot).max(),
        elapsed_ms: start.elapsed().as_secs_f64() * 1_000.0,
        batches,
    };
    Ok(WarmSnapshot { accounts, profile })
}


