//! Coverage of the authenticated shred prefix. Coverage alone never certifies
//! execution or the bank before a transaction.

use std::ops::Range;

use thiserror::Error;

use super::deshredder::DeshreddedBatch;

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum PrefixError {
    #[error("canonical parent must be one or two slots before the shred slot")]
    ParentAge,
    #[error("the slot or its authenticated parent differs from the canonical anchor")]
    ParentMismatch,
    #[error("leader signature for the shred range is unverified")]
    LeaderUnverified,
    #[error("non-contiguous shred prefix: expected {expected}, received {observed}")]
    Gap { expected: u32, observed: u32 },
    #[error("shred range has an invalid end or disagrees with the verified Merkle chain")]
    MerkleLink,
    #[error("canonical parent blockhash does not match an authenticated terminal tick")]
    TerminalHash,
}

/// Created only after obtaining the canonical parent's *terminal FEC root*.
/// The RPC blockhash and a Processed slot notification are different values.
#[derive(Debug)]
pub struct VerifiedPrefix {
    parent_slot: u64,
    slot: u64,
    next_shred: u32,
    next_transaction: u64,
    previous_fec_root: [u8; 32],
}

impl VerifiedPrefix {
    /// Tie the previous slot's authenticated terminal FEC root to the PoH
    /// blockhash from trusted, bank-scoped Geyser block metadata. Only a terminal
    /// tick can anchor a child. Earlier data sets may use unrelated roots.
    pub fn from_matching_parent(
        parent_slot: u64,
        parent_blockhash: [u8; 32],
        parent_terminal: &DeshreddedBatch,
        slot: u64,
    ) -> Result<Self, PrefixError> {
        if !parent_terminal.leader_verified {
            return Err(PrefixError::LeaderUnverified);
        }
        if parent_terminal.slot != parent_slot
            || parent_terminal.terminal_entry_hash != Some(parent_blockhash)
        {
            return Err(PrefixError::TerminalHash);
        }
        Self::from_canonical_parent(parent_slot, parent_terminal.last_fec_root, slot)
    }

    pub fn from_canonical_parent(
        parent_slot: u64,
        parent_terminal_fec_root: [u8; 32],
        slot: u64,
    ) -> Result<Self, PrefixError> {
        if !matches!(slot.checked_sub(parent_slot), Some(1 | 2)) {
            return Err(PrefixError::ParentAge);
        }
        Ok(Self {
            parent_slot,
            slot,
            next_shred: 0,
            next_transaction: 0,
            previous_fec_root: parent_terminal_fec_root,
        })
    }

    /// Advance only from index zero or the last verified range. A missing
    /// range blocks the entire suffix because its write set is unknown.
    pub fn append(&mut self, batch: &DeshreddedBatch) -> Result<Range<u64>, PrefixError> {
        if !batch.leader_verified {
            return Err(PrefixError::LeaderUnverified);
        }
        if (batch.slot, batch.parent_slot) != (self.slot, self.parent_slot) {
            return Err(PrefixError::ParentMismatch);
        }
        if batch.first_shred_index != self.next_shred {
            return Err(PrefixError::Gap {
                expected: self.next_shred,
                observed: batch.first_shred_index,
            });
        }
        let next_shred = batch
            .last_shred_index
            .checked_add(1)
            .ok_or(PrefixError::MerkleLink)?;
        if next_shred <= self.next_shred || batch.previous_fec_root != self.previous_fec_root {
            return Err(PrefixError::MerkleLink);
        }
        let start = self.next_transaction;
        let end = start
            .checked_add(batch.transactions.len() as u64)
            .ok_or(PrefixError::MerkleLink)?;
        self.next_shred = next_shred;
        self.next_transaction = end;
        self.previous_fec_root = batch.last_fec_root;
        Ok(start..end)
    }
}


