//! A shred can nominate routes. Only proven Yellowstone rows can produce
//! candidates for the signing and transport path.

use std::sync::Weak;

use super::*;

pub(super) const MAX_AGE: Duration = Duration::from_millis(15);
pub(super) const BANK_STATE: &str = "stream_confirmed_hybrid";

pub(super) struct PendingShred {
    pub work: Arc<MarketWork>,
    pub routes: Vec<Route>,
    pub slot: u64,
    pub parent_slot: u64,
    pub signature: Signature,
    pub effect_keys: Vec<Pubkey>,
    pub received_at: Instant,
    pub timing: PacketTiming,
}

impl PendingShred {
    fn affected(&self, updates: &BTreeSet<Pubkey>) -> bool {
        updates.iter().any(|key| {
            *key == CLOCK
                || self.work.watch.binary_search(key).is_ok()
                || self.effect_keys.contains(key)
        })
    }

    fn confirm(
        &self,
        cache: &StreamBank,
        context: &ShredQuoteContext<'_>,
        stats: &mut ShredQuoteStats,
    ) -> Option<(EvaluatedGroup, Vec<Candidate>)> {
        let point = cache.shred_effect_frame(
            &self.effect_keys,
            self.slot,
            self.parent_slot,
            self.signature.as_array(),
        )?;
        let bank = match cache.build_market_route(
            &self.work.watch,
            &self.work.rolling_pages,
            &point,
            false,
        ) {
            Ok(bank) => bank,
            Err(error) => {
                count_snapshot_failure(&mut stats.hybrid_snapshot_rejections, &error);
                return None;
            }
        };
        if self.work.oracle_snapshot_blocked(
            &bank,
            QuoteSource::Shredstream,
            &mut stats.oracle_snapshot_groups_blocked,
        ) {
            return None;
        }
        let routes: Vec<_> = self
            .routes
            .iter()
            .copied()
            .filter(|route| check_provisional_amm_vaults(&bank, route).is_ok())
            .collect();
        if routes.is_empty() {
            return None;
        }
        let account = bank.get(&point.address)?.clone();
        let frame = MarketFrame::from_projection(
            point.address,
            point.slot,
            point.write_version,
            &account,
            self.received_at,
        );
        let available = available_wsol(
            &bank,
            context.wsol,
            context.probe,
            context.held_wsol,
        );
        let quote_started = Instant::now();
        let evaluation = hot_path::evaluate_with_cpi(
            frame,
            &bank,
            &routes,
            context.optimizer,
            available,
            context.quote,
        )
        .ok()?;
        let elapsed = self.received_at.elapsed();
        if elapsed > context.quote.max_age {
            return None;
        }
        stats.hybrid_requoted += evaluation.routes_considered as u64;
        stats.hybrid_requote_spot_rejected += evaluation.spot_rejected as u64;
        stats.hybrid_requote_quote_unavailable += evaluation.quote_unavailable as u64;
        stats.hybrid_requote_gross_rejected += evaluation.gross_rejected as u64;
        stats.hybrid_requote_gross_above_cap += evaluation.gross_above_cap as u64;
        stats.hybrid_requote_fee_rejected += evaluation.fee_rejected as u64;
        stats.hybrid_quote_compute.record(quote_started.elapsed());
        if evaluation.candidates.is_empty() && evaluation.quote_unavailable != 0 {
            // A relevant account can still arrive before the same UDP deadline.
            return None;
        }
        stats.hybrid_confirmed_groups += 1;
        stats.hybrid_positive += evaluation.candidates.len() as u64;
        stats.hybrid_frame_to_quote.record(elapsed);
        let identity = ShredIdentity {
            slot: self.slot,
            base_slot: point.slot,
            signature: self.signature,
            bank_state: BANK_STATE,
        };
        Some((
            EvaluatedGroup {
                work: Arc::clone(&self.work),
                trigger: QuoteTrigger::Shred {
                    identity,
                    address: point.address,
                    account,
                    base_write_version: point.write_version,
                    received_at: self.received_at,
                    effect_keys: self.effect_keys.clone(),
                },
                bank: Some(Arc::new(bank)),
                ready: None,
                timing: self.timing,
                source: QuoteSource::Shredstream,
            },
            evaluation.candidates,
        ))
    }
}

#[derive(Default)]
pub(super) struct ShredHybrid {
    pending: Vec<PendingShred>,
    admitted: Vec<AdmittedShred>,
}

struct AdmittedShred {
    allowed: Weak<AtomicBool>,
    observed: HashMap<Pubkey, (u64, Option<u64>)>,
}

impl ShredHybrid {
    pub fn active(&self) -> bool {
        self.pending() || !self.admitted.is_empty()
    }

    pub fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn expire(&mut self, max_age: Duration, stats: &mut ShredQuoteStats) {
        let now = Instant::now();
        self.pending.retain(|group| {
            let expired = now.saturating_duration_since(group.received_at) > max_age;
            stats.hybrid_expired += u64::from(expired);
            !expired
        });
    }

    pub fn queue(
        &mut self,
        group: PendingShred,
        max_age: Duration,
        stats: &mut ShredQuoteStats,
    ) -> bool {
        self.expire(max_age, stats);
        if group.received_at.elapsed() > max_age {
            stats.hybrid_expired += 1;
        } else if self.pending.len() >= SHRED_TRIGGER_CAPACITY {
            stats.hybrid_pending_full += 1;
            return false;
        } else {
            stats.hybrid_pending += 1;
            self.pending.push(group);
        }
        true
    }

    pub fn confirm(
        &mut self,
        cache: &StreamBank,
        context: &ShredQuoteContext<'_>,
        updates: &BTreeSet<Pubkey>,
        retry_all: bool,
        stats: &mut ShredQuoteStats,
    ) -> Vec<(EvaluatedGroup, Vec<Candidate>)> {
        self.expire(context.quote.max_age, stats);
        let mut confirmed = Vec::new();
        self.pending.retain(|group| {
            if !retry_all && !group.affected(updates) {
                return true;
            }
            let Some(result) = group.confirm(cache, context, stats) else {
                return true;
            };
            confirmed.push(result);
            false
        });
        confirmed
    }

    pub fn admit(
        &mut self,
        bank: &Bank,
        keys: impl IntoIterator<Item = Pubkey>,
    ) -> Arc<AtomicBool> {
        let allowed = Arc::new(AtomicBool::new(true));
        self.admitted
            .retain(|item| item.allowed.strong_count() != 0);
        self.admitted.push(AdmittedShred {
            allowed: Arc::downgrade(&allowed),
            observed: keys
                .into_iter()
                .filter_map(|key| {
                    Some((
                        key,
                        (
                            bank.account_observed_slot(&key)?,
                            bank.account_observed_write_version(&key),
                        ),
                    ))
                })
                .collect(),
        });
        allowed
    }

    pub fn observe(&mut self, key: Pubkey, slot: u64, write_version: u64) {
        self.admitted.retain(|item| {
            let Some(allowed) = item.allowed.upgrade() else {
                return false;
            };
            if item
                .observed
                .get(&key)
                .is_some_and(|&old| (slot, Some(write_version)) >= old)
            {
                allowed.store(false, Ordering::Release);
                return false;
            }
            true
        });
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        for item in self.admitted.drain(..) {
            if let Some(allowed) = item.allowed.upgrade() {
                allowed.store(false, Ordering::Release);
            }
        }
    }
}


