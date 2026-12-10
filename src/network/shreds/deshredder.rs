//! Agave 4.1 fixed 32+32 chained-Merkle shreds. The wire layout, erasure
//! regions, and Merkle prefixes follow ledger/src/shred::{merkle, merkle_tree}.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use reed_solomon_erasure::galois_8::ReedSolomon;
use serde::Serialize;
use sha2::{Digest, Sha256};
use solana_message::{VersionedMessage, v1};
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use thiserror::Error;

use crate::state::Pubkey;

const WINDOW_SLOTS: u64 = 8;
const MAX_AHEAD_OF_REFERENCE: u64 = 3;
const MAX_SLOT_SHREDS: u32 = 32_768;
const SHARDS_PER_KIND: usize = 32;
const SHARDS_PER_SET: usize = 2 * SHARDS_PER_KIND;
const MAX_WINDOW_FEC_SETS: usize = 512;
const MAX_ENTRY_BATCH_BYTES: usize = 8 * 1024 * 1024;
const MAX_LEGACY_TRANSACTION_BYTES: usize = 1232;
const SIGNATURE_BYTES: usize = 64;
const DATA_HEADER_BYTES: usize = 88;
const CODE_HEADER_BYTES: usize = 89;
const MERKLE_DATA_BYTES: usize = 1_203;
const MERKLE_CODE_BYTES: usize = 1_228;
const HASH_BYTES: usize = 32;
const PROOF_DEPTH: usize = 6;
const PROOF_ENTRY_BYTES: usize = 20;
const DATA_COMPLETE: u8 = 0x40;
const LAST_IN_SLOT: u8 = 0x80;
const MERKLE_LEAF: &[u8] = b"\x00SOLANA_MERKLE_SHREDS_LEAF";
const MERKLE_NODE: &[u8] = b"\x01SOLANA_MERKLE_SHREDS_NODE";
type Root = [u8; HASH_BYTES];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ShredError {
    #[error("invalid shred wire header, length, or position")]
    Wire,
    #[error("unsupported shred variant or FEC geometry")]
    Variant,
    #[error("shred slot lies outside the retained stream window")]
    SlotWindow,
    #[error("shred data conflicts with previous data for this slot")]
    Conflict,
    #[error("shred Merkle root is inconsistent with reconstructed data")]
    Merkle,
    #[error("shred signature does not verify for this slot's leader")]
    Leader,
    #[error("too many pending FEC sets")]
    Capacity,
    #[error("entry batch has malformed or oversized data")]
    Entries,
    #[error("Reed-Solomon recovery failed")]
    Fec,
}

#[derive(Debug)]
pub struct DeshreddedBatch {
    pub slot: u64,
    pub first_shred_index: u32,
    pub last_shred_index: u32,
    pub first_received_at: Instant,
    pub completed_at: Instant,
    pub recovered_data_shreds: usize,
    pub leader_verified: bool,
    pub entry_count: usize,
    pub transactions: Vec<VersionedTransaction>,
    pub(crate) parent_slot: u64,
    pub(crate) previous_fec_root: [u8; 32],
    pub(crate) last_fec_root: [u8; 32],
    pub(crate) terminal_entry_hash: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct DeshredStats {
    pub data_shreds: u64,
    pub coding_shreds: u64,
    pub duplicate_shreds: u64,
    pub rejected_shreds: u64,
    pub recovered_data_shreds: u64,
    pub fec_failures: u64,
    pub completed_batches: u64,
    pub block_marker_batches: u64,
    pub malformed_batches: u64,
    pub entries_decoded: u64,
    pub emitted_transactions: u64,
    pub dropped_old_slot_shreds: u64,
    pub dropped_future_slot_shreds: u64,
    pub evicted_slots: u64,
    pub evicted_incomplete_sets: u64,
    pub expired_incomplete_sets: u64,
    pub expired_entry_batches: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FecKey {
    slot: u64,
    first_data: u32,
    version: u16,
    resigned: bool,
    root: Root,
    chained_root: Root,
    signature: Signature,
}

impl FecKey {
    fn verify(&self, leader: &Pubkey) -> bool {
        self.signature.verify(leader.as_ref(), &self.root)
    }

    fn erasure_bytes(self) -> usize {
        MERKLE_DATA_BYTES
            - SIGNATURE_BYTES
            - HASH_BYTES
            - PROOF_DEPTH * PROOF_ENTRY_BYTES
            - usize::from(self.resigned) * SIGNATURE_BYTES
    }
}

struct WireShred<'a> {
    key: FecKey,
    position: usize,
    erasure: &'a [u8],
}

impl<'a> WireShred<'a> {
    fn parse(packet: &'a [u8]) -> Result<Self, ShredError> {
        let variant = *packet.get(SIGNATURE_BYTES).ok_or(ShredError::Wire)?;
        let (data, resigned) = match variant >> 4 {
            0x9 => (true, false),
            0xb => (true, true),
            0x6 => (false, false),
            0x7 => (false, true),
            _ => return Err(ShredError::Variant),
        };
        if usize::from(variant & 0x0f) != PROOF_DEPTH {
            return Err(ShredError::Variant);
        }
        let packet_len = if data {
            MERKLE_DATA_BYTES
        } else {
            MERKLE_CODE_BYTES
        };
        if !(packet_len..=MERKLE_CODE_BYTES).contains(&packet.len()) {
            return Err(ShredError::Wire);
        }
        let packet = &packet[..packet_len];
        let slot = u64::from_le_bytes(word(packet, 65)?);
        let index = u32::from_le_bytes(word(packet, 73)?);
        let version = u16::from_le_bytes(word(packet, 77)?);
        let first_data = u32::from_le_bytes(word(packet, 79)?);
        if index >= MAX_SLOT_SHREDS
            || first_data >= MAX_SLOT_SHREDS
            || !first_data.is_multiple_of(SHARDS_PER_KIND as u32)
        {
            return Err(ShredError::Wire);
        }
        let (position, shard_start) = if data {
            let position = index.checked_sub(first_data).ok_or(ShredError::Wire)? as usize;
            if position >= SHARDS_PER_KIND {
                return Err(ShredError::Wire);
            }
            (position, SIGNATURE_BYTES)
        } else {
            let data_count = u16::from_le_bytes(word(packet, 83)?) as usize;
            let code_count = u16::from_le_bytes(word(packet, 85)?) as usize;
            let position = u16::from_le_bytes(word(packet, 87)?) as usize;
            if (data_count, code_count) != (SHARDS_PER_KIND, SHARDS_PER_KIND) {
                return Err(ShredError::Variant);
            }
            if position >= SHARDS_PER_KIND || index != first_data + position as u32 {
                return Err(ShredError::Wire);
            }
            (SHARDS_PER_KIND + position, CODE_HEADER_BYTES)
        };
        let proof_at =
            packet_len - PROOF_DEPTH * PROOF_ENTRY_BYTES - usize::from(resigned) * SIGNATURE_BYTES;
        let chained_at = proof_at - HASH_BYTES;
        let chained_root = word(packet, chained_at)?;
        let root = root_from_proof(
            position,
            hash_parts(&[MERKLE_LEAF, &packet[SIGNATURE_BYTES..proof_at]]),
            &packet[proof_at..proof_at + PROOF_DEPTH * PROOF_ENTRY_BYTES],
        );
        let erasure = &packet[shard_start..chained_at];
        if data {
            data_bounds(erasure, slot, position)?;
        }
        Ok(Self {
            key: FecKey {
                slot,
                first_data,
                version,
                resigned,
                root,
                chained_root,
                signature: Signature::from(word::<SIGNATURE_BYTES>(packet, 0)?),
            },
            position,
            erasure,
        })
    }
}

fn word<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], ShredError> {
    bytes
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(ShredError::Wire)
}

fn data_bounds(shard: &[u8], slot: u64, position: usize) -> Result<(u16, u8, usize), ShredError> {
    let parent_offset = u16::from_le_bytes(word(shard, 83 - SIGNATURE_BYTES)?);
    let flags = shard[85 - SIGNATURE_BYTES];
    let size = usize::from(u16::from_le_bytes(word(shard, 86 - SIGNATURE_BYTES)?));
    if u64::from(parent_offset) > slot
        || (slot != 0 && parent_offset == 0)
        || (flags & LAST_IN_SLOT != 0 && flags & DATA_COMPLETE == 0)
        || (flags & DATA_COMPLETE != 0 && position != SHARDS_PER_KIND - 1)
        || !(DATA_HEADER_BYTES..=SIGNATURE_BYTES + shard.len()).contains(&size)
    {
        return Err(ShredError::Wire);
    }
    Ok((parent_offset, flags, size - SIGNATURE_BYTES))
}

fn hash_parts(parts: &[&[u8]]) -> Root {
    let mut sha = Sha256::new();
    for data in parts {
        sha.update(data);
    }
    sha.finalize().into()
}

fn join(left: &[u8], right: &[u8]) -> Root {
    hash_parts(&[
        MERKLE_NODE,
        &left[..PROOF_ENTRY_BYTES],
        &right[..PROOF_ENTRY_BYTES],
    ])
}

fn root_from_proof(mut position: usize, mut root: Root, proof: &[u8]) -> Root {
    for node in proof.chunks_exact(PROOF_ENTRY_BYTES) {
        root = if position.is_multiple_of(2) {
            join(&root, node)
        } else {
            join(node, &root)
        };
        position >>= 1;
    }
    root
}

fn code_leaf(key: FecKey, position: usize, shard: &[u8]) -> Root {
    let variant = if key.resigned { 0x76 } else { 0x66 };
    let index = key.first_data + position as u32;
    hash_parts(&[
        MERKLE_LEAF,
        &[variant],
        &key.slot.to_le_bytes(),
        &index.to_le_bytes(),
        &key.version.to_le_bytes(),
        &key.first_data.to_le_bytes(),
        &(SHARDS_PER_KIND as u16).to_le_bytes(),
        &(SHARDS_PER_KIND as u16).to_le_bytes(),
        &(position as u16).to_le_bytes(),
        shard,
        &key.chained_root,
    ])
}

fn reed_solomon() -> &'static ReedSolomon {
    static CODEC: OnceLock<ReedSolomon> = OnceLock::new();
    CODEC.get_or_init(|| ReedSolomon::new(SHARDS_PER_KIND, SHARDS_PER_KIND).expect("fixed FEC"))
}

struct FecSet {
    key: FecKey,
    verified_leader: Option<Pubkey>,
    shards: [Option<Arc<[u8]>>; SHARDS_PER_SET],
    first_received_at: Instant,
    data_count: usize,
    total_count: usize,
    tried_recovery: bool,
    complete: bool,
    expired: bool,
}

impl FecSet {
    fn new(key: FecKey, received_at: Instant) -> Self {
        Self {
            key,
            verified_leader: None,
            shards: std::array::from_fn(|_| None),
            first_received_at: received_at,
            data_count: 0,
            total_count: 0,
            tried_recovery: false,
            complete: false,
            expired: false,
        }
    }

    fn finish(&mut self) {
        self.complete = true;
        self.shards.fill(None);
    }

    fn expire(&mut self) {
        self.finish();
        self.expired = true;
    }

    fn recover(&self) -> Result<Vec<(u32, DataPiece)>, ShredError> {
        let mut shards: Vec<_> = self
            .shards
            .iter()
            .map(|shard| shard.as_ref().map(|bytes| bytes.to_vec()))
            .collect();
        reed_solomon()
            .reconstruct(&mut shards)
            .map_err(|_| ShredError::Fec)?;
        let mut leaves = [[0u8; HASH_BYTES]; SHARDS_PER_SET];
        for (index, shard) in shards.iter().enumerate() {
            let shard = shard.as_ref().ok_or(ShredError::Fec)?;
            leaves[index] = if index < SHARDS_PER_KIND {
                hash_parts(&[MERKLE_LEAF, shard, &self.key.chained_root])
            } else {
                code_leaf(self.key, index - SHARDS_PER_KIND, shard)
            };
        }
        let mut width = SHARDS_PER_SET;
        while width > 1 {
            for index in 0..width / 2 {
                leaves[index] = join(&leaves[2 * index], &leaves[2 * index + 1]);
            }
            width /= 2;
        }
        if leaves[0] != self.key.root {
            return Err(ShredError::Merkle);
        }

        let mut recovered = Vec::new();
        for (position, shard) in shards.into_iter().take(SHARDS_PER_KIND).enumerate() {
            if self.shards[position].is_some() {
                continue;
            }
            let shard = shard.ok_or(ShredError::Fec)?;
            let index = self.key.first_data + position as u32;
            let variant = if self.key.resigned { 0xb6 } else { 0x96 };
            if shard.len() != self.key.erasure_bytes()
                || shard[0] != variant
                || u64::from_le_bytes(word(&shard, 1)?) != self.key.slot
                || u32::from_le_bytes(word(&shard, 9)?) != index
                || u16::from_le_bytes(word(&shard, 13)?) != self.key.version
                || u32::from_le_bytes(word(&shard, 15)?) != self.key.first_data
            {
                return Err(ShredError::Conflict);
            }
            recovered.push((
                index,
                DataPiece::new(
                    shard.into(),
                    self.key,
                    position,
                    self.first_received_at,
                    true,
                )?,
            ));
        }
        Ok(recovered)
    }
}

struct DataPiece {
    bytes: Arc<[u8]>,
    end: usize,
    flags: u8,
    parent_offset: u16,
    received_at: Instant,
    recovered: bool,
}

impl DataPiece {
    fn new(
        bytes: Arc<[u8]>,
        key: FecKey,
        position: usize,
        received_at: Instant,
        recovered: bool,
    ) -> Result<Self, ShredError> {
        let (parent_offset, flags, end) = data_bounds(&bytes, key.slot, position)?;
        Ok(Self {
            bytes,
            end,
            flags,
            parent_offset,
            received_at,
            recovered,
        })
    }

    fn data(&self) -> &[u8] {
        &self.bytes[DATA_HEADER_BYTES - SIGNATURE_BYTES..self.end]
    }
}

#[derive(Default)]
struct SlotState {
    sets: BTreeMap<u32, FecSet>,
    data: BTreeMap<u32, DataPiece>,
    boundaries: BTreeSet<u32>,
    emitted: BTreeSet<u32>,
    parent_offset: Option<u16>,
    version: Option<u16>,
    slot_end: Option<u32>,
}

impl SlotState {
    fn check_set(&self, key: FecKey) -> Result<(), ShredError> {
        let width = SHARDS_PER_KIND as u32;
        if self.version.is_some_and(|version| version != key.version)
            || self.slot_end.is_some_and(|last| key.first_data > last)
            || key
                .first_data
                .checked_sub(width)
                .and_then(|previous| self.sets.get(&previous))
                .is_some_and(|previous| previous.key.root != key.chained_root)
            || self
                .sets
                .get(&(key.first_data + width))
                .is_some_and(|next| next.key.chained_root != key.root)
        {
            return Err(ShredError::Conflict);
        }
        Ok(())
    }

    fn data_insert(&mut self, index: u32, piece: DataPiece) -> Result<(), ShredError> {
        self.record_data_header(index, piece.parent_offset, piece.flags)?;
        self.data.insert(index, piece);
        Ok(())
    }

    fn record_data_header(
        &mut self,
        index: u32,
        parent_offset: u16,
        flags: u8,
    ) -> Result<(), ShredError> {
        if self
            .parent_offset
            .is_some_and(|parent| parent != parent_offset)
            || self.slot_end.is_some_and(|last| index > last)
        {
            return Err(ShredError::Conflict);
        }
        if flags & LAST_IN_SLOT != 0 {
            let first_data = index + 1 - SHARDS_PER_KIND as u32;
            if self.slot_end.is_some_and(|last| last != index)
                || self
                    .sets
                    .last_key_value()
                    .is_some_and(|(&last, _)| last > first_data)
            {
                return Err(ShredError::Conflict);
            }
            self.slot_end = Some(index);
        }
        self.parent_offset = Some(parent_offset);
        if flags & DATA_COMPLETE != 0 {
            self.boundaries.insert(index);
        }
        Ok(())
    }

    fn take_ready(
        &mut self,
        slot: u64,
        changed: &[u32],
        leader: Option<&Pubkey>,
        stats: &mut DeshredStats,
        age_limit: Option<(Instant, Duration)>,
    ) -> Vec<DeshreddedBatch> {
        let mut candidates = BTreeSet::new();
        for &index in changed {
            candidates.extend(self.boundaries.range(index..).next().copied());
            if self.boundaries.contains(&index) {
                candidates.extend(self.boundaries.range(index + 1..).next().copied());
            }
        }
        let mut completed = Vec::new();
        for end in candidates {
            if self.emitted.contains(&end) {
                continue;
            }
            let start = self
                .boundaries
                .range(..end)
                .next_back()
                .map_or(0, |last| last + 1);
            if self.data.range(start..=end).count() != (end - start + 1) as usize {
                continue;
            }
            let expired = age_limit.is_some_and(|(received_at, max_age)| {
                self.sets.range(start..=end).any(|(_, set)| {
                    received_at.saturating_duration_since(set.first_received_at) > max_age
                })
            });
            let decoded = (!expired).then(|| self.decode_batch(slot, start, end, leader));
            self.emitted.insert(end);
            for index in start..=end {
                self.data.remove(&index);
            }
            match decoded {
                Some(Ok(Some(batch))) => {
                    stats.completed_batches += 1;
                    stats.entries_decoded += batch.entry_count as u64;
                    stats.emitted_transactions += batch.transactions.len() as u64;
                    completed.push(batch);
                }
                Some(Ok(None)) => stats.block_marker_batches += 1,
                Some(Err(_)) => stats.malformed_batches += 1,
                None => stats.expired_entry_batches += 1,
            }
        }
        completed
    }

    fn decode_batch(
        &self,
        slot: u64,
        start: u32,
        end: u32,
        leader: Option<&Pubkey>,
    ) -> Result<Option<DeshreddedBatch>, ShredError> {
        let parent_slot = slot
            .checked_sub(u64::from(self.parent_offset.ok_or(ShredError::Entries)?))
            .ok_or(ShredError::Entries)?;
        let previous_fec_root = self
            .sets
            .get(&start)
            .ok_or(ShredError::Entries)?
            .key
            .chained_root;
        let last_set_start = end + 1 - SHARDS_PER_KIND as u32;
        let last_fec_root = self
            .sets
            .get(&last_set_start)
            .ok_or(ShredError::Entries)?
            .key
            .root;
        let sets = self.sets.range(start..=end);
        if let Some(leader) = leader
            && !sets
                .clone()
                .all(|(_, set)| set.verified_leader == Some(*leader) || set.key.verify(leader))
        {
            return Err(ShredError::Leader);
        }
        let first_received_at = sets
            .map(|(_, set)| set.first_received_at)
            .chain(
                self.data
                    .range(start..=end)
                    .map(|(_, piece)| piece.received_at),
            )
            .min()
            .ok_or(ShredError::Entries)?;
        let pieces = self.data.range(start..=end);
        let bytes = pieces
            .clone()
            .map(|(_, piece)| piece.data().len())
            .sum::<usize>();
        if bytes > MAX_ENTRY_BATCH_BYTES {
            return Err(ShredError::Entries);
        }
        let mut payload = Vec::with_capacity(bytes);
        let mut recovered_data_shreds = 0;
        for (_, piece) in pieces {
            payload.extend_from_slice(piece.data());
            recovered_data_shreds += usize::from(piece.recovered);
        }
        if payload.len() > 8 && payload.starts_with(&[0; 8]) {
            validate_block_marker(&payload[8..]).ok_or(ShredError::Entries)?;
            // Markers are not replayed here. In particular, do not emit UpdateParent
            // as an empty batch that could bridge an authenticated execution prefix.
            return Ok(None);
        }
        let entries = decode_entries(&payload)?;
        let terminal_entry_hash = (self.slot_end == Some(end))
            .then_some(entries.last_tick_hash)
            .flatten();
        Ok(Some(DeshreddedBatch {
            slot,
            first_shred_index: start,
            last_shred_index: end,
            first_received_at,
            completed_at: Instant::now(),
            recovered_data_shreds,
            leader_verified: leader.is_some(),
            entry_count: entries.count,
            transactions: entries.transactions,
            parent_slot,
            previous_fec_root,
            last_fec_root,
            terminal_entry_hash,
        }))
    }
}

// Agave v4.3 BlockComponent marker V1 and reward-certificate layouts.
// https://github.com/anza-xyz/agave/blob/v4.3/entry/src/block_component.rs
// https://github.com/anza-xyz/agave/blob/v4.3/votor-messages/src/reward_certificate.rs
// Validate the full wire shape without interpreting a marker as consensus evidence.
fn validate_block_marker(bytes: &[u8]) -> Option<()> {
    let [1, 0, variant, length_low, length_high, body @ ..] = bytes else {
        return None;
    };
    let mut body = body;
    if body.len() != usize::from(u16::from_le_bytes([*length_low, *length_high])) {
        return None;
    }
    match variant {
        0 => {
            let [1, footer @ ..] = body else { return None };
            body = footer;
            take_marker_bytes(&mut body, 32 + 8)?; // Bank hash and producer timestamp.
            let user_agent_len = usize::from(take_marker_bytes(&mut body, 1)?[0]);
            take_marker_bytes(&mut body, user_agent_len)?;
            if marker_field_present(&mut body)? {
                take_marker_bytes(&mut body, 8 + 32)?; // Finalization slot and block ID.
                consume_vote_aggregate(&mut body)?;
                if marker_field_present(&mut body)? {
                    consume_vote_aggregate(&mut body)?;
                }
            }
            if marker_field_present(&mut body)? {
                take_marker_bytes(&mut body, 8 + 96)?; // Skip slot and BLS signature.
                consume_reward_bitmap(&mut body)?;
            }
            if marker_field_present(&mut body)? {
                take_marker_bytes(&mut body, 8 + 32 + 96)?; // Notar slot, block ID and signature.
                consume_reward_bitmap(&mut body)?;
            }
        }
        1 | 2 => {
            if take_marker_bytes(&mut body, 1)? != [1] {
                return None;
            }
            take_marker_bytes(&mut body, 8 + 32)?; // Parent slot and block ID.
        }
        3 => {
            take_marker_bytes(&mut body, 8 + 32 + 192)?; // Genesis slot, ID and BLS signature.
            let bitmap_len = u64::from_le_bytes(take_marker_bytes(&mut body, 8)?.try_into().ok()?);
            if bitmap_len > 512 {
                return None;
            }
            take_marker_bytes(&mut body, bitmap_len as usize)?;
        }
        _ => return None,
    }
    body.is_empty().then_some(())
}

fn take_marker_bytes<'a>(input: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (value, remaining) = input.split_at_checked(len)?;
    *input = remaining;
    Some(value)
}

fn marker_field_present(input: &mut &[u8]) -> Option<bool> {
    match take_marker_bytes(input, 1)? {
        [0] => Some(false),
        [1] => Some(true),
        _ => None,
    }
}

fn consume_vote_aggregate(input: &mut &[u8]) -> Option<()> {
    take_marker_bytes(input, 96)?; // Compressed BLS signature.
    let len = u16::from_le_bytes(take_marker_bytes(input, 2)?.try_into().ok()?);
    take_marker_bytes(input, usize::from(len))?;
    Some(())
}

fn consume_reward_bitmap(input: &mut &[u8]) -> Option<()> {
    // The reward certificates use Solana ShortU16. Reject overflow and aliases.
    let mut len = 0;
    for (shift, max) in [(0, 0xff), (7, 0xff), (14, 3)] {
        let value = take_marker_bytes(input, 1)?[0];
        if value > max || (shift != 0 && value == 0) {
            return None;
        }
        len |= usize::from(value & 0x7f) << shift;
        if value < 0x80 {
            take_marker_bytes(input, len)?;
            return Some(());
        }
    }
    None
}

struct DecodedEntries {
    count: usize,
    last_tick_hash: Option<[u8; 32]>,
    transactions: Vec<VersionedTransaction>,
}

fn decode_entries(mut payload: &[u8]) -> Result<DecodedEntries, ShredError> {
    let entry_count = get_count(&mut payload, 48)?;
    let mut transactions = Vec::new();
    let mut last_tick_hash = None;
    for _ in 0..entry_count {
        if payload.len() < 48 {
            return Err(ShredError::Entries);
        }
        // num_hashes and entry hash precede each wincode/bincode-compatible
        // Vec<VersionedTransaction> encoded by Agave's Entry.
        let hash: [u8; 32] = word(payload, 8)?;
        payload = &payload[40..];
        let count = get_count(&mut payload, SIGNATURE_BYTES)?;
        last_tick_hash = (count == 0).then_some(hash);
        for _ in 0..count {
            let before = payload.len();
            let tx: VersionedTransaction =
                wincode::deserialize_from(&mut payload).map_err(|_| ShredError::Entries)?;
            let max_transaction_bytes = match tx.message {
                VersionedMessage::V1(_) => v1::MAX_TRANSACTION_SIZE,
                _ => MAX_LEGACY_TRANSACTION_BYTES,
            };
            if before - payload.len() > max_transaction_bytes
                || tx.sanitize().is_err()
                || tx.signatures.is_empty()
            {
                return Err(ShredError::Entries);
            }
            transactions.push(tx);
        }
    }
    if !payload.is_empty() {
        return Err(ShredError::Entries);
    }
    Ok(DecodedEntries {
        count: entry_count,
        last_tick_hash,
        transactions,
    })
}

fn get_count(payload: &mut &[u8], element_min_bytes: usize) -> Result<usize, ShredError> {
    let count =
        usize::try_from(u64::from_le_bytes(word(payload, 0)?)).map_err(|_| ShredError::Entries)?;
    *payload = &payload[8..];
    if count > payload.len() / element_min_bytes {
        return Err(ShredError::Entries);
    }
    Ok(count)
}

#[derive(Default)]
pub struct Deshredder {
    slots: BTreeMap<u64, SlotState>,
    leaders: BTreeMap<u64, Pubkey>,
    reference_slot: Option<u64>,
    newest_slot: Option<u64>,
    evicted_through: Option<u64>,
    stats: DeshredStats,
    max_fec_age: Option<Duration>,
}

impl Deshredder {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_max_fec_age(max_fec_age: Duration) -> Self {
        Self {
            max_fec_age: Some(max_fec_age),
            ..Self::new()
        }
    }

    /// Keep known roots, boundaries and emitted batches, but discard unpublished payload.
    pub(crate) fn discard_pending(&mut self) {
        for state in self.slots.values_mut() {
            state.data.clear();
            for set in state.sets.values_mut().filter(|set| !set.complete) {
                set.expire();
            }
        }
    }

    pub fn stats(&self) -> DeshredStats {
        self.stats
    }

    /// External stream head, e.g. the latest trusted gRPC slot notification.
    pub fn advance_slot(&mut self, slot: u64) {
        if self.reference_slot.is_some_and(|previous| slot < previous) {
            return;
        }
        self.reference_slot = Some(slot);
        let high = slot.saturating_add(MAX_AHEAD_OF_REFERENCE);
        if self.newest_slot.is_some_and(|newest| newest > high) {
            self.newest_slot = None;
            self.evicted_through = None;
            self.evict_where(|known| known > high);
        }
        self.newest_slot = Some(self.newest_slot.map_or(slot, |newest| newest.max(slot)));
        self.prune_window();
    }

    /// A caller-provided scheduled leader enables authenticated output.
    pub fn set_leader(&mut self, slot: u64, pubkey: Pubkey) {
        if self.slots.get(&slot).is_some_and(|state| {
            state
                .sets
                .values()
                .any(|set| set.verified_leader != Some(pubkey) && !set.key.verify(&pubkey))
        }) {
            self.evict_where(|known| known == slot);
        }
        self.leaders.insert(slot, pubkey);
        while self.leaders.len() > WINDOW_SLOTS as usize + MAX_AHEAD_OF_REFERENCE as usize {
            self.leaders.pop_first();
        }
    }

    pub fn ingest(
        &mut self,
        datagram: &[u8],
        received_at: Instant,
    ) -> Result<Vec<DeshreddedBatch>, ShredError> {
        let result = self.accept(datagram, received_at);
        if result.is_err() {
            self.stats.rejected_shreds += 1;
        }
        result
    }

    fn accept(
        &mut self,
        datagram: &[u8],
        received_at: Instant,
    ) -> Result<Vec<DeshreddedBatch>, ShredError> {
        let wire = WireShred::parse(datagram)?;
        let key = wire.key;
        let slot = key.slot;
        let leader = self.leaders.get(&slot).copied();
        self.check_slot(slot)?;
        let previous_set = self
            .slots
            .get(&slot)
            .and_then(|state| state.sets.get(&key.first_data));
        if let Some(leader) = leader
            && !previous_set
                .is_some_and(|set| set.key == key && set.verified_leader == Some(leader))
            && !key.verify(&leader)
        {
            return Err(ShredError::Leader);
        }
        let known_set = previous_set.is_some();
        if self.newest_slot.is_none_or(|newest| slot > newest) {
            self.newest_slot = Some(slot);
            self.prune_window();
        }
        if !known_set
            && self
                .slots
                .values()
                .map(|state| state.sets.len())
                .sum::<usize>()
                >= MAX_WINDOW_FEC_SETS
        {
            let oldest = self
                .slots
                .first_key_value()
                .map(|(&slot, _)| slot)
                .ok_or(ShredError::Capacity)?;
            if oldest >= slot {
                return Err(ShredError::Capacity);
            }
            self.evict_where(|known| known <= oldest);
            self.evicted_through = Some(oldest);
        }

        let state = self.slots.entry(slot).or_default();
        state.check_set(key)?;
        let set = state
            .sets
            .entry(key.first_data)
            .or_insert_with(|| FecSet::new(key, received_at));
        if set.key != key {
            return Err(ShredError::Conflict);
        }
        set.verified_leader = leader;
        let age_limit = self.max_fec_age.map(|max_age| (received_at, max_age));
        if !set.complete
            && self.max_fec_age.is_some_and(|max_age| {
                received_at.saturating_duration_since(set.first_received_at) > max_age
            })
        {
            set.expire();
            self.stats.expired_incomplete_sets += 1;
            for index in key.first_data..key.first_data + SHARDS_PER_KIND as u32 {
                state.data.remove(&index);
            }
        }
        if set.expired {
            // The validated wire tail can locate a fresh, independent entry batch.
            // The expired set's payload stays absent from the slot.
            if wire.position == SHARDS_PER_KIND - 1 {
                let index = key.first_data + wire.position as u32;
                let (parent, flags, _) = data_bounds(wire.erasure, slot, wire.position)?;
                if flags & DATA_COMPLETE != 0 && !state.boundaries.contains(&index) {
                    state.record_data_header(index, parent, flags)?;
                    return Ok(state.take_ready(
                        slot,
                        &[index],
                        leader.as_ref(),
                        &mut self.stats,
                        age_limit,
                    ));
                }
            }
            return Ok(Vec::new());
        }
        if set.complete || set.shards[wire.position].is_some() {
            self.stats.duplicate_shreds += 1;
            return Ok(Vec::new());
        }
        let is_data = wire.position < SHARDS_PER_KIND;
        let bytes: Arc<[u8]> = Arc::from(wire.erasure);
        let mut pending = Vec::new();
        if is_data {
            self.stats.data_shreds += 1;
            let index = key.first_data + wire.position as u32;
            pending.push((
                index,
                DataPiece::new(bytes.clone(), key, wire.position, received_at, false)?,
            ));
            set.data_count += 1;
        } else {
            self.stats.coding_shreds += 1;
        }
        set.shards[wire.position] = Some(bytes);
        set.total_count += 1;
        set.first_received_at = set.first_received_at.min(received_at);
        if set.data_count == SHARDS_PER_KIND {
            set.finish();
        } else if !set.tried_recovery && set.total_count >= SHARDS_PER_KIND {
            set.tried_recovery = true;
            match set.recover() {
                Ok(recovered) => {
                    self.stats.recovered_data_shreds += recovered.len() as u64;
                    pending.extend(recovered);
                    set.finish();
                }
                Err(_) => self.stats.fec_failures += 1,
            }
        }
        let check_ready = set.complete
            || pending
                .iter()
                .any(|(_, piece)| piece.flags & DATA_COMPLETE != 0);
        state.version = Some(key.version);

        let mut changed = Vec::with_capacity(pending.len());
        for (index, piece) in pending {
            state.data_insert(index, piece)?;
            changed.push(index);
        }
        if check_ready {
            return Ok(state.take_ready(
                slot,
                &changed,
                leader.as_ref(),
                &mut self.stats,
                age_limit,
            ));
        }
        Ok(Vec::new())
    }

    fn check_slot(&mut self, slot: u64) -> Result<(), ShredError> {
        let floor = self
            .newest_slot
            .map_or(0, |newest| newest.saturating_sub(WINDOW_SLOTS - 1));
        let ceiling = self
            .reference_slot
            .map(|reference| reference.saturating_add(MAX_AHEAD_OF_REFERENCE))
            .or_else(|| {
                self.newest_slot
                    .map(|newest| newest.saturating_add(WINDOW_SLOTS))
            });
        if slot < floor || self.evicted_through.is_some_and(|last| slot <= last) {
            self.stats.dropped_old_slot_shreds += 1;
            return Err(ShredError::SlotWindow);
        }
        if ceiling.is_some_and(|ceiling| slot > ceiling) {
            self.stats.dropped_future_slot_shreds += 1;
            return Err(ShredError::SlotWindow);
        }
        Ok(())
    }

    fn prune_window(&mut self) {
        let floor = self
            .newest_slot
            .map_or(0, |newest| newest.saturating_sub(WINDOW_SLOTS - 1));
        self.evict_where(|known| known < floor);
        self.leaders.retain(|&slot, _| slot >= floor);
    }

    fn evict_where(&mut self, remove: impl Fn(u64) -> bool) {
        self.slots.retain(|&slot, state| {
            if !remove(slot) {
                return true;
            }
            self.stats.evicted_slots += 1;
            self.stats.evicted_incomplete_sets +=
                state.sets.values().filter(|set| !set.complete).count() as u64;
            false
        });
    }
}


