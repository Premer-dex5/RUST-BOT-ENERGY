//! Explicitly enabled background ATA/ALT submitter. The read-only observer and
//! the trade pipeline do not call this module.
//! https://solana.com/developers/docs/rpc/http/getfeeformessage
//! https://solana.com/developers/docs/rpc/http/sendtransaction
//! https://solana.com/developers/docs/rpc/http/getsignaturestatuses

use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::read_keypair_file;
use solana_message::{Message, VersionedMessage};
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;
use thiserror::Error;

use super::{
    NetworkError,
    maintenance::{
        ExpenseQuote, SetupAdmission, SetupBudget, SetupError, SetupMode, SetupOutcome, SetupPlan,
        SetupSnapshot, SetupTransport, next_required_setup,
    },
    rpc::Rpc,
};
use crate::state::{BlockhashState, Pubkey};

const MAX_WIRE_BYTES: usize = 1_232;
const ONE_SIGNATURE_PREFIX_BYTES: usize = 65;

#[derive(Debug, Error)]
pub enum SetupRunError {
    #[error(transparent)]
    Network(#[from] NetworkError),
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error("setup plan belongs to a different payer")]
    PayerMismatch,
    #[error("live setup requires an explicitly configured payer keypair file")]
    MissingKeypair,
    #[error("invalid unsigned maintenance message")]
    InvalidMessage,
    #[error("finalized maintenance transaction failed")]
    FinalizedFailure,
    #[error("maintenance submission receipt could not be read, written or synced")]
    SubmissionReceipt,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetupReconciliation {
    Idle,
    UnknownSubmission,
    Pending,
    WaitingForAccount { finalized_slot: u64 },
    Finalized { slot: u64, signature: [u8; 64] },
}

struct PendingSubmission {
    signature: [u8; 64],
    keys: Vec<Pubkey>,
    snapshot_slot: u64,
}

#[derive(Deserialize, Serialize)]
struct SubmissionReceipt {
    payer: Pubkey,
    signature: String,
    min_context_slot: u64,
}

/// A persistent maintenance episode. Keeping one runner per payer carries
/// reservations and a single unresolved submission across invocations.
pub struct RpcSetupRunner<'a> {
    rpc: &'a Rpc,
    payer: Pubkey,
    mode: SetupMode,
    keypair_path: Option<PathBuf>,
    budget: SetupBudget,
    pending: Option<PendingSubmission>,
    receipt_path: Option<PathBuf>,
}

impl<'a> RpcSetupRunner<'a> {
    pub fn new(
        rpc: &'a Rpc,
        payer: Pubkey,
        mode: SetupMode,
        keypair_path: Option<PathBuf>,
        budget: SetupBudget,
    ) -> Self {
        Self {
            rpc,
            payer,
            mode,
            keypair_path,
            budget,
            pending: None,
            receipt_path: None,
        }
    }

    pub(crate) fn with_receipt(mut self, path: PathBuf) -> Self {
        self.receipt_path = Some(path);
        self
    }

    pub fn committed_lamports(&self) -> u64 {
        self.budget.committed_lamports()
    }

    pub async fn run_next(
        &mut self,
        snapshot: &SetupSnapshot,
        required_mints: &[Pubkey],
        lookup_table: Option<Pubkey>,
        desired_addresses: &[Pubkey],
    ) -> Result<Option<SetupOutcome>, SetupRunError> {
        let Some(plan) = next_required_setup(
            snapshot,
            self.payer,
            required_mints,
            lookup_table,
            desired_addresses,
        )?
        else {
            return Ok(None);
        };
        self.run_plan(&plan).await.map(Some)
    }

    /// Refresh the plan's observed accounts, compile the exact message and get
    /// rent and fee quotes. Only the budget's admission reaches `submit` below.
    pub async fn run_plan(&mut self, plan: &SetupPlan) -> Result<SetupOutcome, SetupRunError> {
        if plan.payer() != self.payer {
            return Err(SetupRunError::PayerMismatch);
        }
        if !self.mode.dry_run {
            if !self.mode.allow_live_maintenance {
                return Err(SetupError::LiveDisabled.into());
            }
            if self.keypair_path.is_none() {
                return Err(SetupRunError::MissingKeypair);
            }
            if self.budget.has_pending() {
                return Err(SetupError::PreviousSubmissionPending.into());
            }
        }

        let keys = plan.required_accounts();
        let snapshot = refresh_snapshot(self.rpc, &keys, plan.snapshot_slot()).await?;
        let plan = plan.refreshed(&snapshot)?;
        let blockhash = self.rpc.latest_blockhash().await?;
        let message = make_message(&plan, &blockhash)?;
        let encoded_message = STANDARD.encode(message.serialize());
        let min_context_slot = snapshot.slot().max(blockhash.context_slot);
        let space = plan.required_rent_space();
        let (minimum_rent_lamports, fee) = tokio::try_join!(
            rent_quote(self.rpc, space),
            fee_quote(self.rpc, &encoded_message, min_context_slot),
        )?;
        let quoted = ExpenseQuote {
            rent_space: space,
            minimum_rent_lamports,
            network_fee_lamports: fee.value,
            fee_context_slot: fee.context.slot,
        };
        let mut transport = AdmittedRpcTransport {
            rpc: self.rpc,
            keypair_path: self.keypair_path.as_deref(),
            message,
            encoded_message,
            blockhash,
            min_context_slot: fee.context.slot.max(min_context_slot),
            fee_lamports: fee.value,
            receipt_path: self.receipt_path.as_deref(),
        };
        let outcome = self
            .budget
            .execute(&snapshot, plan, quoted, self.mode, &mut transport)
            .await?;
        if let SetupOutcome::Submitted { signature, .. } = &outcome {
            self.pending = Some(PendingSubmission {
                signature: *signature,
                keys,
                snapshot_slot: snapshot.slot(),
            });
        }
        Ok(outcome)
    }

    /// Continue only after a finalized successful signature and a coherent
    /// finalized read proving the planned account change.
    pub async fn reconcile(&mut self) -> Result<SetupReconciliation, SetupRunError> {
        let Some(pending) = &self.pending else {
            return Ok(if self.budget.has_pending() {
                SetupReconciliation::UnknownSubmission
            } else {
                SetupReconciliation::Idle
            });
        };
        let signature = Signature::from(pending.signature);
        let Some(slot) = finalized_signature(self.rpc, signature, pending.snapshot_slot).await?
        else {
            return Ok(SetupReconciliation::Pending);
        };
        let min_slot = slot.max(pending.snapshot_slot.saturating_add(1));
        let snapshot = refresh_snapshot(self.rpc, &pending.keys, min_slot).await?;
        if !self.budget.observe_finalized_setup(&snapshot)? {
            return Ok(SetupReconciliation::WaitingForAccount {
                finalized_slot: slot,
            });
        }
        let signature = pending.signature;
        if let Some(path) = &self.receipt_path {
            clear_receipt(path)?;
        }
        self.pending = None;
        Ok(SetupReconciliation::Finalized { slot, signature })
    }
}

struct AdmittedRpcTransport<'a> {
    rpc: &'a Rpc,
    keypair_path: Option<&'a Path>,
    message: VersionedMessage,
    encoded_message: String,
    blockhash: BlockhashState,
    min_context_slot: u64,
    fee_lamports: Option<u64>,
    receipt_path: Option<&'a Path>,
}

impl SetupTransport for AdmittedRpcTransport<'_> {
    async fn submit<'a>(
        &'a mut self,
        admission: SetupAdmission<'a>,
    ) -> Result<[u8; 64], SetupError> {
        let plan = admission.plan();
        let prepared = make_message(plan, &self.blockhash)
            .map_err(|_| SetupError::Transport("admitted message is invalid".into()))?;
        if self.fee_lamports != Some(admission.cost().network_fee_lamports)
            || prepared != self.message
        {
            return Err(SetupError::Transport(
                "admitted instruction or fee changed".into(),
            ));
        }
        let path = self
            .keypair_path
            .ok_or_else(|| SetupError::Transport("keypair is not configured".into()))?;
        let keypair = read_keypair_file(path)
            .map_err(|_| SetupError::Transport("cannot read configured keypair".into()))?;
        if keypair.pubkey() != plan.payer() {
            return Err(SetupError::Transport(
                "keypair does not match the authorized payer".into(),
            ));
        }
        let transaction = VersionedTransaction::try_new(prepared, &[&keypair])
            .map_err(|_| SetupError::Transport("cannot sign the admitted message".into()))?;
        let [signature] = transaction.signatures.as_slice() else {
            return Err(SetupError::Transport("unexpected signature count".into()));
        };
        let wire = wincode::serialize(&transaction).map_err(|_| {
            SetupError::Transport("cannot serialize signed maintenance message".into())
        })?;
        let signed_payload = wire
            .get(ONE_SIGNATURE_PREFIX_BYTES..)
            .map(|bytes| STANDARD.encode(bytes));
        if wire.len() > MAX_WIRE_BYTES
            || wire.first() != Some(&1)
            || signed_payload.as_deref() != Some(self.encoded_message.as_str())
        {
            return Err(SetupError::Transport(
                "signed maintenance wire differs from the quote".into(),
            ));
        }
        let serialized = STANDARD.encode(wire);
        if let Some(path) = self.receipt_path {
            write_receipt(path, plan.payer(), *signature, self.min_context_slot)
                .map_err(|error| SetupError::Transport(error.to_string()))?;
            eprintln!(
                "SETUP_POST signature={signature} account={}",
                plan.address()
            );
        }
        let returned: String = self
            .rpc
            .call(
                "sendTransaction",
                json!([serialized, {
                    "encoding":"base64",
                    "skipPreflight":false,
                    "preflightCommitment":"confirmed",
                    "minContextSlot":self.min_context_slot,
                    "maxRetries":0
                }]),
            )
            .await
            .map_err(|error| SetupError::Transport(error.to_string()))?;
        if returned.parse::<Signature>().ok().as_ref() != Some(signature) {
            return Err(SetupError::Transport(
                "RPC did not acknowledge the expected signature".into(),
            ));
        }
        Ok(*signature.as_array())
    }
}

fn make_message(
    plan: &SetupPlan,
    blockhash: &BlockhashState,
) -> Result<VersionedMessage, SetupRunError> {
    compile_setup_message(plan.payer(), plan.instructions(), blockhash)
}

fn compile_setup_message(
    payer: Pubkey,
    instructions: &[Instruction],
    blockhash: &BlockhashState,
) -> Result<VersionedMessage, SetupRunError> {
    if blockhash.blockhash == [0; 32] {
        return Err(SetupRunError::InvalidMessage);
    }
    let message = Message::new_with_blockhash(
        instructions,
        Some(&payer),
        &Hash::new_from_array(blockhash.blockhash),
    );
    if message.header.num_required_signatures != 1
        || !(1..=2).contains(&message.instructions.len())
        || message.instructions.len() != instructions.len()
        || message.account_keys.first() != Some(&payer)
    {
        return Err(SetupRunError::InvalidMessage);
    }
    let message = VersionedMessage::Legacy(message);
    if message.serialize().len() + ONE_SIGNATURE_PREFIX_BYTES > MAX_WIRE_BYTES {
        return Err(SetupRunError::InvalidMessage);
    }
    Ok(message)
}

pub(crate) async fn refresh_snapshot(
    rpc: &Rpc,
    keys: &[Pubkey],
    min_slot: u64,
) -> Result<SetupSnapshot, SetupRunError> {
    let read = rpc.get_multiple_accounts(keys, Some(min_slot)).await?;
    Ok(SetupSnapshot::from_rpc(read.slot, keys, read.rows)?)
}

#[derive(Deserialize)]
struct Context {
    slot: u64,
}

#[derive(Deserialize)]
struct ContextResult<T> {
    context: Context,
    value: T,
}

pub(crate) async fn rent_quote(rpc: &Rpc, bytes: usize) -> Result<u64, NetworkError> {
    rpc.call(
        "getMinimumBalanceForRentExemption",
        json!([bytes, {"commitment":"finalized"}]),
    )
    .await
}

pub(crate) async fn quote_setup_instructions(
    rpc: &Rpc,
    payer: Pubkey,
    instructions: &[Instruction],
    blockhash: &BlockhashState,
    min_slot: u64,
) -> Result<u64, SetupRunError> {
    let message = compile_setup_message(payer, instructions, blockhash)?;
    let encoded = STANDARD.encode(message.serialize());
    fee_quote(rpc, &encoded, min_slot.max(blockhash.context_slot))
        .await?
        .value
        .filter(|&amount| amount > 0)
        .ok_or(SetupError::MissingExpenseQuote.into())
}

fn write_receipt(
    path: &Path,
    payer: Pubkey,
    signature: Signature,
    min_context_slot: u64,
) -> Result<(), SetupRunError> {
    let receipt = SubmissionReceipt {
        payer,
        signature: signature.to_string(),
        min_context_slot,
    };
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|_| SetupRunError::SubmissionReceipt)?;
    let payload = serde_json::to_vec(&receipt).map_err(|_| SetupRunError::SubmissionReceipt)?;
    file.write_all(&payload)
        .and_then(|_| file.sync_all())
        .map_err(|_| SetupRunError::SubmissionReceipt)?;
    sync_parent(path)
}

pub(crate) fn sync_parent(path: &Path) -> Result<(), SetupRunError> {
    #[cfg(unix)]
    fs::File::open(path.parent().unwrap_or_else(|| Path::new(".")))
        .and_then(|parent| parent.sync_all())
        .map_err(|_| SetupRunError::SubmissionReceipt)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn clear_receipt(path: &Path) -> Result<(), SetupRunError> {
    fs::remove_file(path).map_err(|_| SetupRunError::SubmissionReceipt)?;
    sync_parent(path)
}

/// Recover only on a definitive finalized result. A missing or unresolved
/// signature remains a durable block across process restarts.
pub(crate) async fn reconcile_saved_receipt(
    rpc: &Rpc,
    path: &Path,
    payer: Pubkey,
) -> Result<(), SetupRunError> {
    let payload = match fs::read(path) {
        Ok(payload) => payload,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(SetupRunError::SubmissionReceipt),
    };
    let receipt: SubmissionReceipt =
        serde_json::from_slice(&payload).map_err(|_| SetupRunError::SubmissionReceipt)?;
    if receipt.payer != payer {
        return Err(SetupRunError::PayerMismatch);
    }
    let signature = receipt
        .signature
        .parse()
        .map_err(|_| SetupRunError::SubmissionReceipt)?;
    match finalized_signature(rpc, signature, receipt.min_context_slot).await {
        Ok(Some(slot)) => {
            eprintln!("SETUP_RECOVERED signature={signature} slot={slot} status=finalized");
            clear_receipt(path)
        }
        Err(SetupRunError::FinalizedFailure) => {
            eprintln!("SETUP_RECOVERED signature={signature} status=finalized_error");
            clear_receipt(path)?;
            Err(SetupRunError::FinalizedFailure)
        }
        Ok(None) => {
            eprintln!("SETUP_UNRESOLVED signature={signature}");
            Err(SetupError::PreviousSubmissionPending.into())
        }
        Err(error) => Err(error),
    }
}

async fn fee_quote(
    rpc: &Rpc,
    message: &str,
    min_slot: u64,
) -> Result<ContextResult<Option<u64>>, NetworkError> {
    const METHOD: &str = "getFeeForMessage";
    let quote: ContextResult<Option<u64>> = rpc
        .call(
            METHOD,
            json!([message, {
                "commitment":"confirmed", "minContextSlot":min_slot
            }]),
        )
        .await?;
    if quote.context.slot < min_slot {
        return Err(NetworkError::Response(METHOD));
    }
    Ok(quote)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignatureStatus {
    slot: u64,
    confirmation_status: Option<String>,
    err: Value,
}

async fn finalized_signature(
    rpc: &Rpc,
    signature: Signature,
    min_slot: u64,
) -> Result<Option<u64>, SetupRunError> {
    const METHOD: &str = "getSignatureStatuses";
    let response: ContextResult<[Option<SignatureStatus>; 1]> = rpc
        .call(
            METHOD,
            json!([
                [signature.to_string()], {"searchTransactionHistory":true}
            ]),
        )
        .await?;
    let [status] = response.value;
    let Some(status) =
        status.filter(|status| status.confirmation_status.as_deref() == Some("finalized"))
    else {
        return Ok(None);
    };
    if status.slot < min_slot || response.context.slot < status.slot {
        return Err(NetworkError::Response(METHOD).into());
    }
    if !status.err.is_null() {
        return Err(SetupRunError::FinalizedFailure);
    }
    Ok(Some(status.slot))
}


