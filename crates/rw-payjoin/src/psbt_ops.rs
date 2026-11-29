//! The on-chain wallet operations a payjoin send needs, as a port. `rw-litd`
//! implements it over LND's `walletrpc.WalletKit`; tests use a fake.

use crate::journal::Lease;
use std::collections::BTreeMap;
use std::future::Future;

#[derive(Clone, Debug)]
pub struct FundRequest {
    /// address → sats
    pub outputs: BTreeMap<String, u64>,
    pub sat_per_vbyte: u64,
    pub min_confs: i32,
    /// How long the node holds the selected inputs.
    pub lock_expiration_secs: u64,
}

#[derive(Clone, Debug)]
pub struct Funded {
    /// Unsigned PSBT with UTXO info and our BIP 32 derivations.
    pub psbt: Vec<u8>,
    pub leases: Vec<Lease>,
}

#[derive(Clone, Debug)]
pub struct Finalized {
    pub signed_psbt: Vec<u8>,
    pub raw_tx: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PublishError {
    /// The node or its chain backend answered "no". Publishing the same
    /// transaction again will not help.
    #[error("the node refused the transaction: {0}")]
    Refused(String),
    /// The node did not answer (down, starting, locked). The same
    /// transaction can be published again later.
    #[error("the node is unreachable: {0}")]
    Unreachable(String),
}

pub trait PsbtOps: Send + Sync {
    /// Select coins for `outputs`, add change, lease the inputs.
    fn fund_psbt(&self, req: FundRequest) -> impl Future<Output = Result<Funded, String>> + Send;
    /// Sign and finalize every input the node owns. Inputs it does not own
    /// must already be final.
    fn finalize_psbt(&self, psbt: Vec<u8>) -> impl Future<Output = Result<Finalized, String>> + Send;
    fn publish(&self, raw_tx: Vec<u8>, label: String) -> impl Future<Output = Result<(), PublishError>> + Send;
    fn release_leases(&self, leases: Vec<Lease>) -> impl Future<Output = Result<(), String>> + Send;
}
