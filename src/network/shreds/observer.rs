use std::{
    collections::{BTreeSet, HashMap},
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Serialize;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::MissedTickBehavior,
};

use crate::state::{Bank, Pubkey};

use super::{
    MAX_SHRED_DATAGRAM_BYTES, ShredsConfig, VERIFICATION_PREFIX, bind,
    deshredder::{DeshredStats, DeshreddedBatch, Deshredder},
    speculative_state::filter_watched_transaction,
};

const MAX_TRIGGER_SLOT_GAP: u64 = 3;
const MAX_RETAINED_SIGNATURES: usize = 8_192;
const MAX_FEC_AGE: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub(crate) struct ShredTrigger {
    pub(crate) slot: u64,
    pub(crate) parent_slot: u64,
    pub(crate) received_at: Instant,
    pub(crate) transaction: VersionedTransaction,
    pub(crate) watched_writable: Vec<Pubkey>,
    /// Local batch position: high bits hold the first shred index. This is
    /// not the transaction's canonical position in the slot.
    pub(crate) index: u64,
    pub(crate) signature: Signature,
}

struct MarketContext {
    watched: Arc<BTreeSet<Pubkey>>,
    lookup_bank: Bank,
}

#[derive(Default)]
struct ProcessedContext {
    generation: u64,
    market: Option<Arc<MarketContext>>,
}

#[derive(Default, Debug, Serialize)]
pub(crate) struct ObserverReport {
    udp_packets_received: u64,
    udp_bytes_received: u64,
    wrong_source_packets: u64,
    invalid_size_packets: u64,
    verification_challenges: u64,
    no_processed_context: u64,
    watched_transactions: u64,
    filter_rejections: u64,
    unproved_predecessors: u64,
    leader_verified_batches: u64,
    ingress_rejections: u64,
    fec_dropped_stale: u64,
    slot_gap_rejected_batches: u64,
    trigger_queued: u64,
    trigger_queued_age_max_us: u64,
    trigger_dropped: u64,
    trigger_duplicates: u64,
    trigger_queue_full: u64,
    trigger_queue_closed: u64,
    trigger_dedup_at_capacity: u64,
    retained_signatures: usize,
    last_processed_slot: Option<u64>,
    deshred: DeshredStats,
}

pub(crate) struct Observer {
    context: watch::Sender<ProcessedContext>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<io::Result<ObserverReport>>>,
}

impl Observer {
    pub(crate) fn start(
        config: ShredsConfig,
        triggers: mpsc::Sender<ShredTrigger>,
        live: bool,
        on_queue_full: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (socket, receive_buffer) = bind(config.bind_addr)?;
        println!(
            "{}",
            serde_json::json!({"stage":"UDP_SHREDS_READY","bind_addr":socket.local_addr()?,
            "source_ip":config.source_ip,"effective_recv_buffer_bytes":receive_buffer,
            "mode":if live { "live_ingress" } else { "observation" },
            "engine_live":live,"trigger_queue_enabled":true,"send_enabled":false,
            "max_fec_age_ms":MAX_FEC_AGE.as_millis()})
        );
        let (context, mut snapshots) = watch::channel(ProcessedContext::default());
        let (stop, mut shutdown) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut receiver = Deshredder::with_max_fec_age(MAX_FEC_AGE);
            let mut report = ObserverReport::default();
            let mut recent = HashMap::new();
            let mut current: Option<Arc<MarketContext>> = None;
            let mut generation = 0;
            let mut buf = vec![0; 65_536];
            let mut telemetry = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60),
                Duration::from_secs(60),
            );
            telemetry.set_missed_tick_behavior(MissedTickBehavior::Skip);
            'receive: loop {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    _ = triggers.closed() => {
                        report.trigger_queue_closed += 1;
                        break;
                    }
                    update = snapshots.changed() => {
                        if update.is_err() { break; }
                        let (next_generation, next_market) = {
                            let next = snapshots.borrow_and_update();
                            (next.generation, next.market.clone())
                        };
                        if next_generation != generation {
                            receiver.discard_pending();
                            generation = next_generation;
                        }
                        current = next_market;
                        if let Some(context) = &current {
                            let slot = context.lookup_bank.slot();
                            receiver.advance_slot(slot);
                            if report.last_processed_slot != Some(slot) {
                                recent.retain(|_, seen| eligible_slot(slot, *seen));
                                report.retained_signatures = recent.len();
                            }
                            report.last_processed_slot = Some(slot);
                        }
                    }
                    _ = telemetry.tick() => {
                        report.deshred = receiver.stats();
                        println!("{}", serde_json::json!({"stage":"UDP_SHREDS_TELEMETRY","report":report}));
                    }
                    packet = socket.recv_from(&mut buf) => {
                        let (length, peer) = packet?;
                        let received_at = Instant::now();
                        if peer.ip() != config.source_ip {
                            report.wrong_source_packets += 1;
                            continue;
                        }
                        report.udp_packets_received += 1;
                        report.udp_bytes_received += length as u64;
                        if !(1..=MAX_SHRED_DATAGRAM_BYTES).contains(&length) {
                            report.invalid_size_packets += 1;
                            continue;
                        }
                        let data = &buf[..length];
                        if data.starts_with(VERIFICATION_PREFIX) {
                            report.verification_challenges += 1;
                            continue;
                        }
                        let Some(context) = &current else {
                            report.no_processed_context += 1;
                            continue;
                        };
                        let Ok(batches) = receiver.ingest(data, received_at) else {
                            report.ingress_rejections += 1;
                            continue;
                        };
                        for batch in batches {
                            if !enqueue_batch(batch, context, &triggers, &mut recent, &mut report, &on_queue_full) {
                                break 'receive;
                            }
                        }
                    }
                }
            }
            report.deshred = receiver.stats();
            Ok(report)
        });
        Ok(Self {
            context,
            stop,
            task: Some(task),
        })
    }

    pub(crate) fn publish_processed(&self, watched: Arc<BTreeSet<Pubkey>>, lookup_bank: Bank) {
        let mut market = Some(Arc::new(MarketContext {
            watched,
            lookup_bank,
        }));
        self.context.send_modify(|current| {
            std::mem::swap(&mut current.market, &mut market);
        });
    }

    pub(crate) fn reset(&self) {
        let mut market = None;
        self.context.send_modify(|current| {
            current.generation = current.generation.wrapping_add(1);
            std::mem::swap(&mut current.market, &mut market);
        });
    }

    pub(crate) async fn finish(mut self) -> io::Result<ObserverReport> {
        self.stop.send_replace(true);
        self.task
            .take()
            .expect("observer task exists")
            .await
            .map_err(io::Error::other)?
    }
}

fn eligible_slot(base: u64, shred: u64) -> bool {
    shred
        .checked_sub(base)
        .is_some_and(|gap| gap <= MAX_TRIGGER_SLOT_GAP)
}

fn eligible_fec_age(first_received_at: Instant, now: Instant) -> Option<Duration> {
    let age = now.saturating_duration_since(first_received_at);
    (age <= MAX_FEC_AGE).then_some(age)
}

fn enqueue_batch(
    batch: DeshreddedBatch,
    context: &MarketContext,
    sender: &mpsc::Sender<ShredTrigger>,
    recent: &mut HashMap<Signature, u64>,
    report: &mut ObserverReport,
    on_queue_full: &impl Fn(),
) -> bool {
    report.leader_verified_batches += u64::from(batch.leader_verified);
    if eligible_fec_age(batch.first_received_at, Instant::now()).is_none() {
        report.fec_dropped_stale += 1;
        return true;
    }
    if !eligible_slot(context.lookup_bank.slot(), batch.slot) {
        report.slot_gap_rejected_batches += 1;
        return true;
    }
    let batch_index = u64::from(batch.first_shred_index) << 32;
    for (ordinal, transaction) in batch.transactions.into_iter().enumerate() {
        let matched = match filter_watched_transaction(
            &transaction,
            &context.lookup_bank,
            batch.slot,
            &context.watched,
        ) {
            Ok(Some(matched)) => matched,
            Ok(None) => continue,
            Err(_) => {
                report.filter_rejections += 1;
                continue;
            }
        };
        // Decoding and source filtering do not verify the exact bank
        // predecessor, including when a leader signature is present.
        report.watched_transactions += 1;
        report.unproved_predecessors += 1;
        let signature = matched.signature;
        let watched_writable = matched.watched_writable;
        if recent.contains_key(&signature) {
            report.trigger_duplicates += 1;
            report.trigger_dropped += 1;
            continue;
        }
        if recent.len() >= MAX_RETAINED_SIGNATURES {
            report.trigger_dedup_at_capacity += 1;
            report.trigger_dropped += 1;
            continue;
        }
        let trigger = ShredTrigger {
            slot: batch.slot,
            parent_slot: batch.parent_slot,
            received_at: batch.first_received_at,
            transaction,
            watched_writable,
            index: batch_index | ordinal as u64,
            signature,
        };
        let Some(age) = eligible_fec_age(batch.first_received_at, Instant::now()) else {
            report.fec_dropped_stale += 1;
            break;
        };
        match sender.try_send(trigger) {
            Ok(()) => {
                recent.insert(signature, batch.slot);
                report.trigger_queued += 1;
                report.trigger_queued_age_max_us =
                    report.trigger_queued_age_max_us.max(age.as_micros() as u64);
                report.retained_signatures = recent.len();
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                report.trigger_queue_full += 1;
                report.trigger_dropped += 1;
                on_queue_full();
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                report.trigger_queue_closed += 1;
                report.trigger_dropped += 1;
                return false;
            }
        }
    }
    true
}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}


