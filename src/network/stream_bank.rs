//! Route snapshots over one generation of exact account subscriptions.
//!
//! Finalized RPC rows are per-key observations, not a shared RPC bank. A
//! stream overlay keeps their provenance and requires watched slot ancestry
//! before treating an unchanged row as available at a later slot.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU64,
    time::Instant,
};

use thiserror::Error;

use crate::{
    dex::{DexKind, QuoteError},
    router::graph::Route,
    state::{AccountVersion, Bank, Clock, Pubkey},
};

use super::indexer::{CLOCK, vaults_for_pool};

const SLOT_HISTORY: usize = 512;
const CLOCK_HISTORY: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct FramePoint {
    pub address: Pubkey,
    pub slot: u64,
    pub write_version: u64,
    pub bank_id: Option<u64>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(super) enum StreamBankError {
    #[error("no stream observation for trigger account {0}")]
    Trigger(Pubkey),
    #[error("no exact Clock bytes for slot {0}")]
    Clock(u64),
    #[error("no processed notice for slot {0}")]
    Unprocessed(u64),
    #[error("dead or conflicting bank at slot {0}")]
    Fork(u64),
    #[error("incomplete ancestry for account {0} at slot {1}")]
    Lineage(Pubkey, u64),
    #[error("account {0} has a newer observed version at slot {1}")]
    Future(Pubkey, u64),
    #[error("no proven observation for route account {0}")]
    Unknown(Pubkey),
    #[error("account {0} has conflicting RPC and stream bytes at slot {1}")]
    SeedConflict(Pubkey, u64),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(super) enum VaultCoherenceError {
    #[error(transparent)]
    InvalidPool(#[from] QuoteError),
    #[error("provisional pool {pool} has vaults {vaults:?} with observed slots {slots:?}")]
    Unaligned {
        pool: Pubkey,
        vaults: [Pubkey; 2],
        slots: [Option<NonZeroU64>; 2],
    },
    #[error(
        "provisional pool {pool} has no common transaction for vaults {vaults:?} in open slot {slot}"
    )]
    UnprovenTransaction {
        pool: Pubkey,
        vaults: [Pubkey; 2],
        slot: u64,
    },
}

#[derive(Clone, Copy)]
pub(super) struct AdaptiveOraclePair {
    pub pool: Pubkey,
    pub oracle: Pubkey,
}

impl AdaptiveOraclePair {
    pub(super) fn coherent(self, bank: &Bank) -> bool {
        let Some(slot) = bank.account_observed_slot(&self.pool) else {
            return false;
        };
        if slot == 0 || slot > bank.slot() || bank.account_observed_slot(&self.oracle) != Some(slot)
        {
            return false;
        }
        match (
            bank.account_transaction(&self.pool),
            bank.account_transaction(&self.oracle),
        ) {
            // Both writes in the swap have separate write versions.
            (Some(pool), Some(oracle)) => pool == oracle,
            // StreamBank seeds are finalized bank observations. A stream
            // row without a signature still has a write version.
            (None, None) => {
                bank.account_observed_write_version(&self.pool).is_none()
                    && bank.account_observed_write_version(&self.oracle).is_none()
            }
            _ => false,
        }
    }
}

/// While a slot is open, a newer update for only one reserve can expose a
/// temporary ratio which never existed as an executable AMM bank.
pub(super) fn check_provisional_amm_vaults(
    bank: &Bank,
    route: &Route,
) -> Result<(), VaultCoherenceError> {
    for leg in route.legs() {
        if !matches!(
            leg.dex,
            DexKind::PumpSwap | DexKind::RaydiumCpmm | DexKind::RaydiumAmmV4
        ) {
            continue;
        }
        check_pool_vaults(bank, leg.dex, leg.pool)?;
    }
    Ok(())
}

fn check_pool_vaults(bank: &Bank, dex: DexKind, pool: Pubkey) -> Result<(), VaultCoherenceError> {
    let vaults = vaults_for_pool(bank, dex, pool)?;
    let slots = vaults.map(|key| bank.account_observed_slot(&key).and_then(NonZeroU64::new));
    if slots[0].is_none() || slots[0] != slots[1] {
        return Err(VaultCoherenceError::Unaligned {
            pool,
            vaults,
            slots,
        });
    }
    if slots[0].map(NonZeroU64::get) == Some(bank.slot()) {
        let [left, right] = vaults.map(|key| bank.account_transaction(&key));
        if left.is_none() || left != right {
            return Err(VaultCoherenceError::UnprovenTransaction {
                pool,
                vaults,
                slot: bank.slot(),
            });
        }
    }
    Ok(())
}

#[derive(Default)]
struct SlotProof {
    processed: bool,
    finalized: bool,
    certified: bool,
    parent: Option<u64>,
    bank_id: Option<u64>,
    conflicted: bool,
    dead: bool,
}

impl SlotProof {
    fn observe_bank(&mut self, bank_id: Option<u64>) {
        if let Some(bank_id) = bank_id {
            self.conflicted |= self.bank_id.is_some_and(|known| known != bank_id);
            self.bank_id.get_or_insert(bank_id);
        }
    }

    fn observe_parent(&mut self, slot: u64, parent: Option<u64>) {
        if let Some(parent) = parent {
            self.conflicted |= parent >= slot || self.parent.is_some_and(|known| known != parent);
            self.parent.get_or_insert(parent);
        }
    }

    fn invalid(&self) -> bool {
        self.dead || self.conflicted
    }
}

struct AccountRow {
    version: AccountVersion,
    transaction: Option<[u8; 64]>,
    certified: bool,
    conflict: bool,
    // Completing a same-version write's transaction proof must not refresh its age.
    first_received_at: Option<Instant>,
}

impl AccountRow {
    fn new(
        version: AccountVersion,
        certified: bool,
        transaction: Option<[u8; 64]>,
        first_received_at: Option<Instant>,
    ) -> Self {
        Self {
            version,
            transaction,
            certified,
            conflict: false,
            first_received_at,
        }
    }

    fn observe(
        &mut self,
        candidate: AccountVersion,
        certified: bool,
        transaction: Option<[u8; 64]>,
        received_at: Option<Instant>,
    ) -> bool {
        let current = (self.version.slot, self.version.write_version);
        let incoming = (candidate.slot, candidate.write_version);
        if current < incoming {
            *self = Self::new(candidate, certified, transaction, received_at);
            return true;
        }
        if current == incoming {
            self.conflict |= self.version.account != candidate.account
                || self
                    .transaction
                    .zip(transaction)
                    .is_some_and(|(old, new)| old != new);
            if !self.conflict && self.transaction.is_none() && transaction.is_some() {
                self.transaction = transaction;
                return true;
            }
        }
        false
    }

    fn observe_stream(
        &mut self,
        version: AccountVersion,
        certified: bool,
        signature: Option<[u8; 64]>,
        received_at: Instant,
    ) -> Option<Instant> {
        if self.observe(version, certified, signature, Some(received_at)) {
            self.first_received_at
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct StreamBank {
    generation: u64,
    // None is quarantine until the provider acknowledges the filter.
    watched: HashMap<Pubkey, Option<u64>>,
    seeds: HashMap<Pubkey, AccountRow>,
    writes: HashMap<Pubkey, AccountRow>,
    prior_writes: HashMap<Pubkey, AccountRow>,
    clocks: BTreeMap<u64, AccountRow>,
    slots: BTreeMap<u64, SlotProof>,
    replay_start: Option<u64>,
    first_processed: Option<u64>,
    finalized_tip: Option<u64>,
    certified_tip: Option<u64>,
    certified_start: Option<u64>,
    certification_broken: bool,
}

impl StreamBank {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn reset(&mut self) {
        let mut watched = std::mem::take(&mut self.watched);
        watched.values_mut().for_each(|coverage| *coverage = None);
        *self = Self {
            generation: self.generation + 1,
            watched,
            ..Self::default()
        };
    }

    pub(super) fn retain(&mut self, keys: &[Pubkey]) {
        let next: BTreeSet<_> = keys.iter().copied().chain([CLOCK]).collect();
        if next.len() == self.watched.len() && next.iter().all(|key| self.watched.contains_key(key))
        {
            return;
        }
        self.generation += 1;
        self.watched.retain(|key, _| next.contains(key));
        self.seeds.retain(|key, _| next.contains(key));
        self.writes.retain(|key, _| next.contains(key));
        self.prior_writes.retain(|key, _| next.contains(key));
        for key in next {
            self.watched.entry(key).or_insert(None);
        }
    }

    /// Call before opening the initial subscription at `from_slot`. Coverage
    /// still needs slot evidence, so this alone does not certify a replay.
    pub(super) fn set_replay_start(&mut self, slot: u64) {
        self.replay_start = Some(slot);
        for floor in self.watched.values_mut() {
            *floor = Some(slot);
        }
    }

    /// The caller has witnessed activation of these exact account filters.
    pub(super) fn cover_keys(&mut self, keys: &[Pubkey], floor: u64) {
        for key in keys {
            if let Some(known) = self.watched.get_mut(key) {
                *known = Some(known.map_or(floor, |known| known.min(floor)));
            }
        }
    }

    /// `accounts` are finalized observations. Every explicit null is retained,
    /// including when RPC happens to report an older version than the stream.
    pub(super) fn merge_seed(
        &mut self,
        accounts: BTreeMap<Pubkey, AccountVersion>,
        seed_generation: u64,
    ) -> bool {
        if seed_generation != self.generation {
            return false;
        }
        for (key, version) in accounts {
            if !self.watched.contains_key(&key) || version.write_version.is_some() {
                continue;
            }
            use std::collections::hash_map::Entry;
            match self.seeds.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(AccountRow::new(version, false, None, None));
                }
                Entry::Occupied(mut entry) => {
                    entry.get_mut().observe(version, false, None, None);
                }
            }
        }
        true
    }

    #[cfg(test)]
    fn account(&mut self, address: Pubkey, version: AccountVersion, bank_id: Option<u64>) -> bool {
        self.account_with_provenance(address, version, bank_id, None, Instant::now())
            .is_some()
    }

    pub(super) fn account_with_provenance(
        &mut self,
        address: Pubkey,
        version: AccountVersion,
        bank_id: Option<u64>,
        signature: Option<[u8; 64]>,
        received_at: Instant,
    ) -> Option<Instant> {
        version.write_version?;
        if !self.watched.contains_key(&address) {
            return None;
        }
        let slot = version.slot;
        let proof = self.slots.entry(slot).or_default();
        if proof.dead {
            return None;
        }
        proof.observe_bank(bank_id);
        if proof.invalid() && proof.certified {
            self.certification_broken = true;
        }
        let certified = proof.certified && !proof.invalid();
        let stream_row =
            |version| AccountRow::new(version, certified, signature, Some(received_at));
        let updated = if address == CLOCK {
            use std::collections::btree_map::Entry;
            match self.clocks.entry(slot) {
                Entry::Vacant(entry) => {
                    entry.insert(stream_row(version));
                    Some(received_at)
                }
                Entry::Occupied(mut entry) => {
                    entry
                        .get_mut()
                        .observe_stream(version, certified, signature, received_at)
                }
            }
        } else {
            use std::collections::hash_map::Entry;
            match self.writes.entry(address) {
                Entry::Vacant(entry) => {
                    entry.insert(stream_row(version));
                    Some(received_at)
                }
                Entry::Occupied(mut entry) if entry.get().version.slot < slot => {
                    let previous = entry.insert(stream_row(version));
                    if !self
                        .slots
                        .get(&previous.version.slot)
                        .is_some_and(|row| row.dead)
                    {
                        self.prior_writes.insert(address, previous);
                    }
                    Some(received_at)
                }
                Entry::Occupied(mut entry) if entry.get().version.slot == slot => entry
                    .get_mut()
                    .observe_stream(version, certified, signature, received_at),
                Entry::Occupied(_) => {
                    match self.prior_writes.entry(address) {
                        Entry::Vacant(entry) => {
                            entry.insert(stream_row(version));
                        }
                        Entry::Occupied(mut entry) => {
                            entry.get_mut().observe_stream(
                                version,
                                certified,
                                signature,
                                received_at,
                            );
                        }
                    }
                    None
                }
            }
        };
        self.prune();
        updated
    }

    pub(super) fn processed(
        &mut self,
        slot: u64,
        parent: Option<u64>,
        bank_id: Option<u64>,
    ) -> bool {
        let first = self.first_processed.is_none();
        self.first_processed.get_or_insert(slot);
        if first && self.replay_start.is_none() {
            self.watched.values_mut().for_each(|floor| {
                floor.get_or_insert(slot);
            });
        }
        let proof = self.slots.entry(slot).or_default();
        proof.processed = true;
        proof.observe_parent(slot, parent);
        proof.observe_bank(bank_id);
        let invalid = proof.invalid();
        self.certification_broken |= invalid && proof.certified;
        self.certify_finalized_tip();
        self.prune();
        invalid
    }

    pub(super) fn observe_provisional_slot(
        &mut self,
        slot: u64,
        parent: Option<u64>,
        bank_id: Option<u64>,
    ) -> bool {
        let proof = self.slots.entry(slot).or_default();
        proof.observe_parent(slot, parent);
        proof.observe_bank(bank_id);
        let invalid = proof.invalid();
        self.certification_broken |= invalid && proof.certified;
        self.prune();
        invalid
    }

    pub(super) fn has_provisional_parent(&self, frame: &FramePoint) -> bool {
        self.slots.get(&frame.slot).is_some_and(|target| {
            !target.invalid()
                && !target.processed
                && target
                    .parent
                    .and_then(|parent| self.slots.get(&parent))
                    .is_some_and(|parent| parent.processed && !parent.invalid())
                && !matches!((target.bank_id, frame.bank_id), (Some(a), Some(b)) if a != b)
        })
    }

    /// UDP is a hint, while each effect row must be a live account update
    /// carrying the exact source transaction in the recorded stream branch.
    pub(super) fn shred_effect_frame(
        &self,
        keys: &[Pubkey],
        slot: u64,
        parent: u64,
        signature: &[u8; 64],
    ) -> Option<FramePoint> {
        let target = self.slots.get(&slot)?;
        let predecessor = self.slots.get(&parent)?;
        if target.invalid()
            || target.parent != Some(parent)
            || !predecessor.processed
            || predecessor.invalid()
        {
            return None;
        }
        let mut frame = None;
        for &address in keys {
            let observed_from = self.watched.get(&address).copied().flatten()?;
            let row = self.writes.get(&address)?;
            if slot < observed_from
                || row.version.slot != slot
                || row.conflict
                || row.version.account.is_none()
                || row.transaction.as_ref() != Some(signature)
                || self
                    .select(&address, slot)
                    .ok()
                    .is_none_or(|(selected, _)| !std::ptr::eq(row, selected))
            {
                return None;
            }
            frame.get_or_insert(FramePoint {
                address,
                slot,
                write_version: row.version.write_version?,
                bank_id: target.bank_id,
            });
        }
        frame
    }

    pub(super) fn slot_invalid(&self, slot: u64) -> bool {
        self.slots.get(&slot).is_some_and(SlotProof::invalid)
    }

    pub(super) fn finalized(&mut self, slot: u64, parent: Option<u64>, bank_id: Option<u64>) {
        let proof = self.slots.entry(slot).or_default();
        proof.finalized = true;
        proof.observe_parent(slot, parent);
        proof.observe_bank(bank_id);
        self.certification_broken |= proof.invalid() && proof.certified;
        self.finalized_tip = Some(self.finalized_tip.map_or(slot, |old| old.max(slot)));
        self.certify_finalized_tip();
        self.prune();
    }

    pub(super) fn dead(&mut self, slot: u64) {
        let proof = self.slots.entry(slot).or_default();
        proof.dead = true;
        self.certification_broken |= proof.certified;
        self.reject_market_slot(slot);
        self.prune();
    }

    fn reject_market_slot(&mut self, slot: u64) {
        self.prior_writes.retain(|_, row| row.version.slot != slot);
        for (address, row) in &mut self.writes {
            // Only a preceding stream version can be restored. With no such
            // evidence leave the rejected row as a barrier to older seed bytes.
            if row.version.slot == slot {
                if let Some(prior) = self.prior_writes.remove(address) {
                    *row = prior;
                } else {
                    row.conflict = true;
                }
            }
        }
    }

    fn prune(&mut self) {
        while self.slots.len() > SLOT_HISTORY {
            self.slots.pop_first();
        }
        while self.clocks.len() > CLOCK_HISTORY {
            self.clocks.pop_first();
        }
    }

    fn certify_finalized_tip(&mut self) {
        if self.certification_broken {
            return;
        }
        let Some(tip) = self.finalized_tip else {
            return;
        };
        let Some(start) = self.replay_start.or(self.first_processed) else {
            return;
        };
        let stop = self.certified_tip.unwrap_or(start);
        if tip < start || self.certified_tip.is_some_and(|old| tip <= old) {
            return;
        }
        let mut chain = BTreeSet::new();
        let mut cursor = tip;
        loop {
            if cursor == stop {
                if self.slots.get(&cursor).is_some_and(SlotProof::invalid) {
                    return;
                }
                chain.insert(cursor);
                break;
            }
            let Some(proof) = self.slots.get(&cursor) else {
                return;
            };
            if cursor < stop || proof.invalid() || !proof.processed {
                return;
            }
            chain.insert(cursor);
            let Some(parent) = proof.parent else { return };
            cursor = parent;
        }
        for slot in &chain {
            if let Some(proof) = self.slots.get_mut(slot) {
                proof.certified = true;
            }
        }
        for row in self
            .writes
            .values_mut()
            .chain(self.prior_writes.values_mut())
        {
            row.certified |= chain.contains(&row.version.slot);
        }
        // A complete, finalized parent chain proves that observed alternatives
        // in this range do not belong to it, even without a Dead notice.
        let excluded: Vec<_> = self
            .slots
            .range(stop..=tip)
            .filter_map(|(&slot, _)| (!chain.contains(&slot)).then_some(slot))
            .collect();
        for slot in excluded {
            if let Some(proof) = self.slots.get_mut(&slot) {
                proof.dead = true;
            }
            self.reject_market_slot(slot);
        }
        self.certified_start.get_or_insert(start);
        self.certified_tip = Some(tip);
    }

    pub(super) fn latest(&self, key: &Pubkey) -> Option<&AccountVersion> {
        if *key == CLOCK {
            return self.clocks.iter().rev().find_map(|(&slot, row)| {
                (!row.conflict && !self.slots.get(&slot).is_some_and(SlotProof::invalid))
                    .then_some(&row.version)
            });
        }
        self.writes
            .get(key)
            .into_iter()
            .chain(self.seeds.get(key))
            .filter(|row| {
                !row.conflict
                    && !self
                        .slots
                        .get(&row.version.slot)
                        .is_some_and(SlotProof::invalid)
            })
            .map(|row| &row.version)
            .max_by_key(|row| (row.slot, row.write_version))
    }

    pub(super) fn known(&self, key: &Pubkey) -> bool {
        self.latest(key).is_some()
    }

    pub(super) fn latest_clock(&self) -> Option<Clock> {
        let version = self.latest(&CLOCK)?;
        Bank::decode_clock(version.account.as_ref()?).filter(|clock| clock.slot == version.slot)
    }

    /// Compare a periodic finalized RPC check only when the stream can prove
    /// the row through the requested finalized context. Never promotes it.
    pub(super) fn at_finalized(&self, key: &Pubkey, slot: u64) -> Option<&AccountVersion> {
        if self.certification_broken
            || self.certified_tip.is_none_or(|tip| slot > tip)
            || self.certified_start.is_none_or(|start| slot < start)
            || self
                .slots
                .get(&slot)
                .is_none_or(|proof| !proof.certified || proof.invalid())
        {
            return None;
        }
        if *key == CLOCK {
            let row = self.clocks.get(&slot)?;
            return (!row.conflict).then_some(&row.version);
        }
        let (row, finalized_seed) = self.select(key, slot).ok()?;
        let observed_from = self.watched.get(key).copied().flatten()?;
        if row.version.slot < observed_from {
            return None;
        }
        (row.certified
            || (finalized_seed
                && self
                    .certified_start
                    .is_some_and(|start| row.version.slot >= start)))
        .then_some(&row.version)
    }

    #[cfg(test)]
    pub(super) fn build(
        &self,
        keys: &[Pubkey],
        frame: &FramePoint,
        settled: bool,
    ) -> Result<Bank, StreamBankError> {
        self.build_market_route(keys, &[], frame, settled)
    }

    /// Keep a coherent view of all usable rows, but allow a moving page to
    /// be absent until the quote or builder actually requires it.
    pub(super) fn build_market_route(
        &self,
        keys: &[Pubkey],
        rolling_pages: &[Pubkey],
        frame: &FramePoint,
        settled: bool,
    ) -> Result<Bank, StreamBankError> {
        let proof = self.lineage(frame, settled)?;
        let effective = self
            .writes
            .get(&frame.address)
            .ok_or(StreamBankError::Trigger(frame.address))?;
        if (effective.version.slot, effective.version.write_version)
            != (frame.slot, Some(frame.write_version))
            || effective.version.account.is_none()
            || effective.conflict
            || !keys.contains(&frame.address)
        {
            return Err(StreamBankError::Trigger(frame.address));
        }
        self.build_view(keys, frame, proof, &[], false, None, rolling_pages)
    }

    /// State of a closed gRPC bank. The UDP event is a separate prediction
    /// input and is never inserted as an account write in this cache.
    pub(super) fn build_processed(
        &self,
        keys: &[Pubkey],
        market_keys: &[Pubkey],
        slot: u64,
    ) -> Result<Bank, StreamBankError> {
        self.build_processed_view(keys, market_keys, slot, false, None)
    }

    /// Share a closed view across route groups. Each group must reject its
    /// own invalid keys. Only keys that are market rows for every group that
    /// uses them may use the prior-write lookup.
    pub(super) fn build_relay_routes(
        &self,
        keys: &[Pubkey],
        market_keys: &[Pubkey],
        slot: u64,
    ) -> Result<(Bank, BTreeMap<Pubkey, StreamBankError>), StreamBankError> {
        let mut errors = BTreeMap::new();
        let bank = self.build_processed_view(keys, market_keys, slot, false, Some(&mut errors))?;
        Ok((bank, errors))
    }

    /// Hypothetical market transition only. A later auxiliary row supplies
    /// no evidence about this bank, so leave it absent. The trade's own
    /// snapshot later uses build_processed, including strict funding checks.
    pub(super) fn build_relay_projection(
        &self,
        keys: &[Pubkey],
        market_keys: &[Pubkey],
        slot: u64,
    ) -> Result<Bank, StreamBankError> {
        self.build_processed_view(keys, market_keys, slot, true, None)
    }

    fn build_processed_view(
        &self,
        keys: &[Pubkey],
        market_keys: &[Pubkey],
        slot: u64,
        omit_future_auxiliary: bool,
        account_errors: Option<&mut BTreeMap<Pubkey, StreamBankError>>,
    ) -> Result<Bank, StreamBankError> {
        let write_version = self
            .clocks
            .get(&slot)
            .and_then(|row| row.version.write_version)
            .ok_or(StreamBankError::Clock(slot))?;
        let clock = FramePoint {
            address: CLOCK,
            slot,
            write_version,
            bank_id: None,
        };
        let proof = self.lineage(&clock, true)?;
        self.build_view(
            keys,
            &clock,
            proof,
            market_keys,
            omit_future_auxiliary,
            account_errors,
            &[],
        )
    }

    /// Resolve the closed parent bank using the processed stream's branch.
    /// This does not attest the trigger's position or execution in `slot`.
    pub(super) fn relay_predecessor_slot(&self, slot: u64, parent: u64) -> Option<u64> {
        if !matches!(slot.checked_sub(parent), Some(1..=3)) {
            return None;
        }
        let target = self.slots.get(&slot)?;
        let predecessor = self.slots.get(&parent)?;
        (target.processed
            && !target.invalid()
            && target.parent == Some(parent)
            && predecessor.processed
            && !predecessor.invalid())
        .then_some(parent)
    }

    /// UDP does not establish a fork on its own. Reject positive evidence of
    /// a conflicting lineage while allowing an as-yet unobserved ancestor.
    pub(super) fn relay_branch_compatible(&self, base: u64, slot: u64, parent: u64) -> bool {
        if parent >= slot
            || self.slots.get(&slot).is_some_and(|known| {
                known.invalid() || known.parent.is_some_and(|value| value != parent)
            })
            || self.slots.get(&parent).is_some_and(SlotProof::invalid)
        {
            return false;
        }
        if slot == base {
            return true;
        }
        let mut cursor = parent;
        while cursor > base {
            let Some(known) = self.slots.get(&cursor) else {
                return true;
            };
            if known.invalid() {
                return false;
            }
            let Some(next) = known.parent else {
                return true;
            };
            cursor = next;
        }
        cursor == base
    }

    fn build_view(
        &self,
        keys: &[Pubkey],
        frame: &FramePoint,
        mut proof: BTreeSet<u64>,
        prior_market_keys: &[Pubkey],
        omit_future_auxiliary: bool,
        mut account_errors: Option<&mut BTreeMap<Pubkey, StreamBankError>>,
        rolling_pages: &[Pubkey],
    ) -> Result<Bank, StreamBankError> {
        let clock = self
            .clocks
            .get(&frame.slot)
            .filter(|row| {
                !row.conflict
                    && row
                        .version
                        .account
                        .as_ref()
                        .and_then(Bank::decode_clock)
                        .is_some_and(|clock| clock.slot == frame.slot)
            })
            .ok_or(StreamBankError::Clock(frame.slot))?;
        proof.insert(frame.slot);
        let through_certified = !self.certification_broken
            && self.certified_tip.is_some_and(|tip| proof.contains(&tip));
        let mut accounts = Vec::with_capacity(keys.len() + 1);
        accounts.push((CLOCK, clock.version.clone(), clock.transaction));
        for &key in keys.iter().filter(|&&key| key != CLOCK) {
            let use_prior = prior_market_keys.binary_search(&key).is_ok();
            let select = || {
                let (row, finalized_seed) = self.select_row(&key, frame.slot, use_prior)?;
                let slot = row.version.slot;
                let post_subscription = self
                    .watched
                    .get(&key)
                    .copied()
                    .flatten()
                    .is_some_and(|floor| slot >= floor);
                let canonical = proof.contains(&slot)
                    || (through_certified
                        && (row.certified
                            || (finalized_seed
                                && self.certified_start.is_some_and(|start| slot >= start)
                                && self.certified_tip.is_some_and(|tip| slot <= tip))));
                // Before coverage is established an RPC row is unobserved, not
                // proof of presence or absence. An unproven stream write still
                // blocks the route; do not fall back to older bytes.
                if finalized_seed && !post_subscription && !self.writes.contains_key(&key) {
                    return Ok(None);
                }
                if !post_subscription || !canonical {
                    return Err(StreamBankError::Lineage(key, slot));
                }
                Ok(Some(row))
            };
            match select() {
                Ok(Some(row)) => accounts.push((key, row.version.clone(), row.transaction)),
                Ok(None) | Err(StreamBankError::Unknown(_)) => {}
                Err(StreamBankError::Future(..)) if omit_future_auxiliary && !use_prior => {}
                Err(_) if rolling_pages.binary_search(&key).is_ok() => {}
                Err(error) => match account_errors.as_deref_mut() {
                    Some(errors) => {
                        errors.insert(key, error);
                    }
                    None => return Err(error),
                },
            }
        }
        Ok(Bank::from_observed_accounts(frame.slot, accounts)
            .with_write_version(frame.write_version))
    }

    fn lineage(&self, frame: &FramePoint, settled: bool) -> Result<BTreeSet<u64>, StreamBankError> {
        let target = self
            .slots
            .get(&frame.slot)
            .ok_or(StreamBankError::Unprocessed(frame.slot))?;
        if target.invalid()
            || matches!((target.bank_id, frame.bank_id), (Some(a), Some(b)) if a != b)
        {
            return Err(StreamBankError::Fork(frame.slot));
        }
        let mut cursor = if settled || target.processed {
            frame.slot
        } else if let Some(parent) = target.parent {
            parent
        } else {
            // Provisional quotes may precede the target's Processed notice.
            // They are revalidated against the actual parent before use.
            self.slots
                .range(..frame.slot)
                .rev()
                .find_map(|(&slot, row)| row.processed.then_some(slot))
                .ok_or(StreamBankError::Unprocessed(frame.slot))?
        };
        let mut result = BTreeSet::new();
        loop {
            let Some(slot) = self.slots.get(&cursor) else {
                if cursor != frame.slot && self.replay_start == Some(cursor) {
                    result.insert(cursor);
                }
                break;
            };
            if slot.invalid() {
                return Err(StreamBankError::Fork(cursor));
            }
            if !slot.processed {
                break;
            }
            result.insert(cursor);
            if self.certified_tip == Some(cursor) && !self.certification_broken {
                break;
            }
            let Some(parent) = slot.parent else { break };
            cursor = parent;
        }
        if settled && !result.contains(&frame.slot) {
            return Err(StreamBankError::Unprocessed(frame.slot));
        }
        Ok(result)
    }

    fn select(&self, key: &Pubkey, target: u64) -> Result<(&AccountRow, bool), StreamBankError> {
        self.select_row(key, target, false)
    }

    fn select_row(
        &self,
        key: &Pubkey,
        target: u64,
        allow_prior_write: bool,
    ) -> Result<(&AccountRow, bool), StreamBankError> {
        let seed = self.seeds.get(key);
        let write = self.writes.get(key);
        // The relay can arrive after the next gRPC bank has started writing
        // rows. Retain the proven closed market view, never a later row or
        // an older wallet balance, when choosing the prediction's baseline.
        let write = if allow_prior_write && write.is_some_and(|row| row.version.slot > target) {
            self.prior_writes
                .get(key)
                .filter(|row| row.version.slot <= target)
                .or(write)
        } else {
            write
        };
        if let Some(future) = seed
            .into_iter()
            .chain(write)
            .filter(|row| row.version.slot > target)
            .map(|row| row.version.slot)
            .max()
        {
            return Err(StreamBankError::Future(*key, future));
        }
        if let (Some(seed), Some(write)) = (seed, write)
            && seed.version.slot == write.version.slot
            && seed.version.account != write.version.account
        {
            return Err(StreamBankError::SeedConflict(*key, seed.version.slot));
        }
        let (row, is_seed) = match (seed, write) {
            (Some(seed), Some(write)) if seed.version.slot > write.version.slot => (seed, true),
            (_, Some(write)) => (write, false),
            (Some(seed), None) => (seed, true),
            (None, None) => return Err(StreamBankError::Unknown(*key)),
        };
        let slot = row.version.slot;
        if self.slots.get(&slot).is_some_and(SlotProof::invalid) {
            return Err(StreamBankError::Fork(slot));
        }
        if row.conflict {
            return Err(StreamBankError::SeedConflict(*key, slot));
        }
        Ok((row, is_seed))
    }
}


