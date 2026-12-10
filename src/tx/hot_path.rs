//! Frame admission, exact quotes and packet signing. This module has no RPC or transport handle.

use std::time::{Duration, Instant};

use solana_message::AddressLookupTableAccount;
use solana_signer::Signer;
use thiserror::Error;

use crate::{
    dex::QuoteError,
    network::laserstream::StreamEvent,
    router::{
        graph::Route,
        optimizer::{Candidate, Evaluation, InputPolicy, Optimizer},
    },
    state::{Account, Bank, BlockhashState, Pubkey},
};

use super::builder::{BuildError, BuildInput, SignedPacket, build_and_sign_live_tx};

#[derive(Clone, Copy)]
pub struct MarketFrame<'a> {
    pub address: Pubkey,
    pub slot: u64,
    pub write_version: u64,
    pub received_at: Instant,
    account: &'a Account,
}

impl<'a> MarketFrame<'a> {
    pub(crate) fn from_projection(
        address: Pubkey,
        base_slot: u64,
        base_write_version: u64,
        account: &'a Account,
        udp_received_at: Instant,
    ) -> Self {
        Self {
            address,
            slot: base_slot,
            write_version: base_write_version,
            received_at: udp_received_at,
            account,
        }
    }

    pub fn from_stream(event: &'a StreamEvent) -> Option<Self> {
        let StreamEvent::Account {
            address,
            slot,
            write_version,
            account: Some(account),
            received_at,
            is_startup: false,
            ..
        } = event
        else {
            return None;
        };
        Some(Self {
            address: *address,
            slot: *slot,
            write_version: *write_version,
            received_at: *received_at,
            account,
        })
    }

    pub fn matches(self, bank: &Bank) -> bool {
        bank.slot() == self.slot && bank.get(&self.address) == Some(self.account)
    }
}

#[derive(Debug, Error)]
pub enum HotPathError {
    #[error("frame and prepared bank differ")]
    FrameBankMismatch,
    #[error("market frame is stale")]
    StaleFrame,
    #[error(transparent)]
    Quote(#[from] QuoteError),
    #[error(transparent)]
    Build(#[from] BuildError),
}

#[derive(Clone, Copy)]
pub(crate) struct QuoteAdmission {
    pub max_age: Duration,
    pub via_cpi: bool,
    pub input_policy: InputPolicy,
    pub max_trade_input_lamports: u64,
}

pub fn evaluate(
    frame: MarketFrame<'_>,
    bank: &Bank,
    routes: &[Route],
    optimizer: &Optimizer,
    available_wsol: u64,
    max_age: Duration,
) -> Result<Evaluation, HotPathError> {
    evaluate_with_cpi(
        frame,
        bank,
        routes,
        optimizer,
        available_wsol,
        QuoteAdmission {
            max_age,
            via_cpi: false,
            input_policy: InputPolicy::DefaultOptimizer,
            max_trade_input_lamports: u64::MAX,
        },
    )
}

pub(crate) fn evaluate_with_cpi(
    frame: MarketFrame<'_>,
    bank: &Bank,
    routes: &[Route],
    optimizer: &Optimizer,
    available_wsol: u64,
    admission: QuoteAdmission,
) -> Result<Evaluation, HotPathError> {
    if frame.received_at.elapsed() > admission.max_age {
        return Err(HotPathError::StaleFrame);
    }
    if !frame.matches(bank) {
        return Err(HotPathError::FrameBankMismatch);
    }
    Ok(optimizer.evaluate_routes_with_cpi(
        routes, bank, available_wsol, admission.via_cpi, admission.input_policy,
        admission.max_trade_input_lamports,
    )?)
}

pub struct SigningContext<'a> {
    pub signer: &'a dyn Signer,
    pub blockhash: BlockhashState,
    pub lookup_tables: &'a [AddressLookupTableAccount],
    pub priority_micro_lamports: u64,
    pub tip_account: Option<Pubkey>,
}

pub struct PreparedPacket {
    pub packet: SignedPacket,
    pub grpc_recv_to_build: Duration,
    pub total_hot_path: Duration,
    pub signed_at: Instant,
}

pub fn sign(
    frame: MarketFrame<'_>,
    bank: &Bank,
    candidate: &Candidate,
    context: SigningContext<'_>,
    max_age: Duration,
) -> Result<PreparedPacket, HotPathError> {
    sign_with_cpi(frame, bank, candidate, context, max_age, None)
}

pub(crate) fn sign_with_cpi(
    frame: MarketFrame<'_>,
    bank: &Bank,
    candidate: &Candidate,
    context: SigningContext<'_>,
    max_age: Duration,
    cpi_program: Option<Pubkey>,
) -> Result<PreparedPacket, HotPathError> {
    if frame.received_at.elapsed() > max_age {
        return Err(HotPathError::StaleFrame);
    }
    let prepared = prepare_signed(frame, bank, candidate, context, cpi_program)?;
    if prepared.total_hot_path > max_age {
        return Err(HotPathError::StaleFrame);
    }
    Ok(prepared)
}

pub(crate) fn prepare_signed(
    frame: MarketFrame<'_>,
    bank: &Bank,
    candidate: &Candidate,
    context: SigningContext<'_>,
    cpi_program: Option<Pubkey>,
) -> Result<PreparedPacket, BuildError> {
    let grpc_recv_to_build = frame.received_at.elapsed();
    let packet = build_and_sign_live_tx(
        BuildInput {
            bank,
            candidate,
            signer: context.signer,
            blockhash: context.blockhash,
            lookup_tables: context.lookup_tables,
            priority_micro_lamports: context.priority_micro_lamports,
            tip_account: context.tip_account,
        },
        cpi_program,
    )?;
    let signed_at = Instant::now();
    let total_hot_path = signed_at.saturating_duration_since(frame.received_at);
    Ok(PreparedPacket {
        packet,
        grpc_recv_to_build,
        total_hot_path,
        signed_at,
    })
}
