use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solana_signature::Signature;
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc};

use crate::{
    router::optimizer::Candidate,
    state::{Bank, Pubkey},
};

const SCHEMA: &str = "post_quote_bank_v1";
// Independently encoded chunks bound each journal line below systemd's limits,
// including when an individual account has a large, poorly compressible body.
const CHUNK_BYTES: usize = 8 * 1024;

type ArchiveError = Box<dyn std::error::Error + Send + Sync>;

pub(super) struct PostQuoteSnapshot {
    pub bank: Arc<Bank>,
    pub shred_route_watch: Option<Vec<Pubkey>>,
    pub candidate: Candidate,
    pub frame_address: Pubkey,
    pub frame_slot: u64,
    pub write_version: u64,
    pub quote_source: &'static str,
    pub shred_origin: Option<(u64, Signature, &'static str)>,
    pub signature: Signature,
}

impl PostQuoteSnapshot {
    pub(super) fn validate(&self) -> io::Result<()> {
        validate_snapshot(&self.bank, &self.candidate, self.frame_slot)
    }
}

#[derive(Debug, Error)]
pub(super) enum PostQuoteArchiveError {
    #[error("post-quote archive queue is full")]
    Full,
    #[error("post-quote archive is unavailable")]
    Unavailable,
    #[error("post-quote archive writer failed to join: {0}")]
    Join(String),
    #[error(
        "{count} post-quote snapshots failed and {written} were written; first failure for {signature} at slot {slot}: {source}"
    )]
    Write {
        count: usize,
        written: usize,
        signature: Signature,
        slot: u64,
        #[source]
        source: ArchiveError,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PostQuoteArchiveStats {
    pub written: usize,
    pub failed: usize,
}

pub(super) struct PostQuoteArchive {
    requests: mpsc::Sender<PostQuoteSnapshot>,
    healthy: Arc<AtomicBool>,
    writer: thread::JoinHandle<Result<PostQuoteArchiveStats, PostQuoteArchiveError>>,
}

struct WriterHealth(Arc<AtomicBool>);

impl Drop for WriterHealth {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) struct PostQuotePermit {
    slot: mpsc::OwnedPermit<PostQuoteSnapshot>,
    healthy: Arc<AtomicBool>,
}

impl PostQuotePermit {
    pub(super) fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// The caller checks health and commits this reservation at POST admission.
    /// An admitted POST hands its exact snapshot to the worker before transport.
    pub(super) fn enqueue(self, snapshot: PostQuoteSnapshot) {
        drop(self.slot.send(snapshot));
    }
}

impl PostQuoteArchive {
    pub(super) fn start(capacity: usize) -> io::Result<Self> {
        Self::start_with_sink(capacity, |row| {
            let mut line = row.to_string();
            line.push('\n');
            io::stdout().lock().write_all(line.as_bytes())
        })
    }

    fn start_with_sink(
        capacity: usize,
        sink: impl FnMut(&Value) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        if !(1..=Semaphore::MAX_PERMITS).contains(&capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid post-quote archive queue capacity",
            ));
        }
        let (requests, receiver) = mpsc::channel(capacity);
        let healthy = Arc::new(AtomicBool::new(true));
        let worker_health = WriterHealth(Arc::clone(&healthy));
        let writer = thread::Builder::new()
            .name("post-quote-archive".into())
            .spawn(move || archive_worker(receiver, worker_health, sink))?;
        Ok(Self {
            requests,
            healthy,
            writer,
        })
    }

    pub(super) fn try_reserve(&self) -> Result<PostQuotePermit, PostQuoteArchiveError> {
        let slot = self
            .requests
            .clone()
            .try_reserve_owned()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => PostQuoteArchiveError::Full,
                mpsc::error::TrySendError::Closed(_) => PostQuoteArchiveError::Unavailable,
            })?;
        if !self.healthy.load(Ordering::Acquire) {
            return Err(PostQuoteArchiveError::Unavailable);
        }
        Ok(PostQuotePermit {
            slot,
            healthy: Arc::clone(&self.healthy),
        })
    }

    /// Call after all submission tasks finish or drop their reservations.
    /// The last sender closes the channel and the worker drains before joining.
    pub(super) async fn shutdown(self) -> Result<PostQuoteArchiveStats, PostQuoteArchiveError> {
        let Self {
            requests, writer, ..
        } = self;
        drop(requests);
        tokio::task::spawn_blocking(move || {
            writer
                .join()
                .map_err(|_| PostQuoteArchiveError::Join("archive writer panicked".into()))?
        })
        .await
        .map_err(|error| PostQuoteArchiveError::Join(error.to_string()))?
    }
}

fn archive_worker(
    mut receiver: mpsc::Receiver<PostQuoteSnapshot>,
    healthy: WriterHealth,
    mut sink: impl FnMut(&Value) -> io::Result<()>,
) -> Result<PostQuoteArchiveStats, PostQuoteArchiveError> {
    let mut stats = PostQuoteArchiveStats::default();
    let mut first_failure = None;
    while let Some(snapshot) = receiver.blocking_recv() {
        let signature = snapshot.signature.to_string();
        let result = journal_rows(&snapshot, &signature).and_then(|rows| {
            for row in &rows {
                sink(row)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            healthy.0.store(false, Ordering::Release);
            stats.failed += 1;
            let row = json!({
                "stage": "POST_QUOTE_SNAPSHOT_ERROR",
                "signature": signature,
                "slot": snapshot.frame_slot,
                "error": error.to_string(),
            });
            if sink(&row).is_err() {
                let _ = writeln!(io::stderr().lock(), "{row}");
            }
            first_failure.get_or_insert((snapshot.signature, snapshot.frame_slot, error));
        } else {
            stats.written += 1;
        }
    }
    match first_failure {
        Some((signature, slot, source)) => Err(PostQuoteArchiveError::Write {
            count: stats.failed,
            written: stats.written,
            signature,
            slot,
            source,
        }),
        None => Ok(stats),
    }
}

fn validate_snapshot(bank: &Bank, candidate: &Candidate, frame_slot: u64) -> io::Result<()> {
    if candidate.route.legs().len() != candidate.quote.legs.len() || frame_slot != bank.slot() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "quote snapshot does not match the frame or route",
        ));
    }
    Ok(())
}

fn journal_rows(snapshot: &PostQuoteSnapshot, signature: &str) -> Result<Vec<Value>, ArchiveError> {
    snapshot.validate()?;
    let PostQuoteSnapshot {
        bank,
        candidate,
        frame_address,
        frame_slot,
        write_version,
        quote_source,
        shred_origin,
        ..
    } = snapshot;
    let relay = shred_origin.map(|(slot, signature, state)| {
        json!({
            "shred_slot":slot, "base_slot":frame_slot, "trigger_signature":signature.to_string(),
            "state":state,
        })
    });
    let quote = &candidate.quote;
    let economics = candidate.economics;
    let route = candidate.route.legs();

    let mut entries: Vec<_> = bank
        .entries()
        .filter(|(key, _)| {
            snapshot.shred_route_watch.as_ref().is_none_or(|watch| {
                **key == super::indexer::CLOCK || watch.binary_search(key).is_ok()
            })
        })
        .collect();
    entries.sort_unstable_by_key(|(pubkey, _)| **pubkey);
    let accounts: Vec<_> = entries.iter().map(|(pubkey, account)| json!({
        "pubkey": pubkey.to_string(),
        "owner": account.owner.to_string(),
        "lamports": account.lamports,
        "executable": account.executable,
        "data": STANDARD.encode(&account.data),
        "observed_slot": bank.account_observed_slot(pubkey),
        "write_version": bank.account_observed_write_version(pubkey),
        "transaction": bank.account_transaction(pubkey).map(|bytes| Signature::from(*bytes).to_string()),
    })).collect();
    let legs: Vec<_> = route
        .iter()
        .zip(&quote.legs)
        .map(|(leg, result)| {
            json!({
                "pool": leg.pool.to_string(),
                "dex": leg.dex,
                "mint_in": leg.mint_in.to_string(),
                "mint_out": leg.mint_out.to_string(),
                "quote": result,
            })
        })
        .collect();
    let clock = bank.clock().map(|clock| {
        json!({
            "slot": clock.slot,
            "epoch": clock.epoch,
            "unix_timestamp": clock.unix_timestamp,
        })
    });
    let raw = serde_json::to_vec(&json!({
        "schema": SCHEMA,
        "signature": signature,
        "slot": bank.slot(),
        "frame": {
            "address": frame_address.to_string(),
            "slot": frame_slot,
            "write_version": write_version,
            "quote_source": quote_source,
        },
        "clock": clock,
        "relay": relay,
        "accounts": accounts,
        "quote": {
            "amount_in": quote.amount_in,
            "amount_out": quote.amount_out,
            "gross_profit_lamports": quote.gross_profit(),
            "transit_haircut_bps": quote.transit_haircut_bps,
            "legs": legs,
        },
        "economics": {
            "compute_unit_limit": economics.compute_unit_limit,
            "network_fee_lamports": economics.network_fee_lamports,
            "priority_fee_lamports": economics.priority_fee_lamports,
            "tip_lamports": economics.tip_lamports,
            "net_lamports": economics.net_lamports,
            "final_min_out": economics.final_min_out,
            "min_wsol_gain": economics.final_min_out.checked_sub(quote.amount_in),
        },
    }))?;

    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw)?;
    let compressed = encoder.finish()?;
    let chunk_count = compressed.len().div_ceil(CHUNK_BYTES);
    let mut rows = Vec::with_capacity(chunk_count + 1);
    rows.push(json!({
        "stage": "POST_QUOTE_SNAPSHOT",
        "schema": SCHEMA,
        "encoding": "gzip+base64",
        "signature": signature,
        "slot": bank.slot(),
        "quote_source": quote_source,
        "relay": relay,
        "account_count": entries.len(),
        "leg_count": route.len(),
        "chunk_count": chunk_count,
        "raw_bytes": raw.len(),
        "compressed_bytes": compressed.len(),
        "sha256": format!("{:x}", Sha256::digest(&raw)),
        "compressed_sha256": format!("{:x}", Sha256::digest(&compressed)),
    }));
    rows.extend(
        compressed
            .chunks(CHUNK_BYTES)
            .enumerate()
            .map(|(index, chunk)| {
                json!({
                    "stage": "POST_QUOTE_SNAPSHOT_CHUNK",
                    "signature": signature,
                    "chunk_index": index,
                    "data": STANDARD.encode(chunk),
                })
            }),
    );
    Ok(rows)
}


