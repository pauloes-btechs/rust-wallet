//! [`rw_payjoin::PsbtOps`] over LND's `walletrpc.WalletKit`. Payjoin needs
//! the signed transaction *before* it is broadcast, which `SendCoins`
//! (sign + broadcast in one call) can't give. Needs only on-chain
//! permissions (`onchain:read`, `onchain:write`).

use crate::client::LitdClient;
use crate::proto::{lnrpc, walletrpc};
use rw_payjoin::{Finalized, FundRequest, Funded, Lease, PsbtOps, PublishError};
use tonic::Code;

pub struct LndPsbtOps {
    client: LitdClient,
}

impl LndPsbtOps {
    pub fn new(client: LitdClient) -> Self {
        Self { client }
    }
}

fn display_txid(op: &Option<lnrpc::OutPoint>) -> Result<(String, u32), String> {
    let op = op.as_ref().ok_or("LND returned a UTXO lease without an outpoint")?;
    let txid = if !op.txid_str.is_empty() {
        op.txid_str.clone()
    } else {
        let mut b = op.txid_bytes.clone();
        b.reverse();
        hex::encode(b)
    };
    Ok((txid, op.output_index))
}

/// LND reports a rejected broadcast two ways: in-band as `publish_error`, or
/// as a gRPC error carrying the backend's reason (on regtest, btcd's
/// "mandatory script verify flag failed" arrives as status UNKNOWN). Both
/// are refusals. Only "LND did not answer" and startup states are retried.
pub fn classify_publish_status(s: &tonic::Status) -> PublishError {
    let m = s.message().to_ascii_lowercase();
    let not_ready = ["wallet locked", "not yet ready", "in the process of starting", "unknown service"]
        .iter()
        .any(|p| m.contains(p));
    match s.code() {
        Code::Unavailable
        | Code::DeadlineExceeded
        | Code::Cancelled
        | Code::ResourceExhausted
        | Code::Unimplemented => PublishError::Unreachable(s.message().to_string()),
        _ if not_ready => PublishError::Unreachable(s.message().to_string()),
        _ => PublishError::Refused(s.message().to_string()),
    }
}

impl PsbtOps for LndPsbtOps {
    async fn fund_psbt(&self, req: FundRequest) -> Result<Funded, String> {
        use walletrpc::fund_psbt_request::{Fees, Template};
        let r = self
            .client
            .wallet_kit()
            .fund_psbt(walletrpc::FundPsbtRequest {
                template: Some(Template::Raw(walletrpc::TxTemplate {
                    inputs: vec![],
                    outputs: req.outputs.into_iter().collect(),
                })),
                fees: Some(Fees::SatPerVbyte(req.sat_per_vbyte)),
                min_confs: req.min_confs,
                spend_unconfirmed: false,
                lock_expiration_seconds: req.lock_expiration_secs,
                ..Default::default()
            })
            .await
            .map_err(|s| s.message().to_string())?
            .into_inner();
        let leases = r
            .locked_utxos
            .iter()
            .map(|l| {
                display_txid(&l.outpoint).map(|(txid, vout)| Lease { lock_id_hex: hex::encode(&l.id), txid, vout })
            })
            .collect::<Result<_, _>>()?;
        Ok(Funded { psbt: r.funded_psbt, leases })
    }

    async fn finalize_psbt(&self, psbt: Vec<u8>) -> Result<Finalized, String> {
        let r = self
            .client
            .wallet_kit()
            .finalize_psbt(walletrpc::FinalizePsbtRequest { funded_psbt: psbt, account: String::new() })
            .await
            .map_err(|s| s.message().to_string())?
            .into_inner();
        Ok(Finalized { signed_psbt: r.signed_psbt, raw_tx: r.raw_final_tx })
    }

    async fn publish(&self, raw_tx: Vec<u8>, label: String) -> Result<(), PublishError> {
        let r = self
            .client
            .wallet_kit()
            .publish_transaction(walletrpc::Transaction { tx_hex: raw_tx, label })
            .await
            .map_err(|s| classify_publish_status(&s))?
            .into_inner();
        if r.publish_error.is_empty() {
            Ok(())
        } else {
            Err(PublishError::Refused(r.publish_error))
        }
    }

    async fn release_leases(&self, leases: Vec<Lease>) -> Result<(), String> {
        let mut wk = self.client.wallet_kit();
        for l in leases {
            wk.release_output(walletrpc::ReleaseOutputRequest {
                id: hex::decode(&l.lock_id_hex).map_err(|e| e.to_string())?,
                outpoint: Some(lnrpc::OutPoint { txid_bytes: vec![], txid_str: l.txid, output_index: l.vout }),
            })
            .await
            .map_err(|s| s.message().to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_classification() {
        let u = |s: tonic::Status| matches!(classify_publish_status(&s), PublishError::Unreachable(_));
        assert!(u(tonic::Status::unavailable("eof")));
        assert!(u(tonic::Status::unknown("wallet locked, unlock it to enable full RPC access")));
        assert!(u(tonic::Status::unknown("the RPC server is in the process of starting up")));
        assert!(!u(tonic::Status::unknown("mandatory-script-verify-flag-failed")));
        assert!(!u(tonic::Status::invalid_argument("bad tx")));
    }

    #[test]
    fn lease_txid_from_bytes_is_display_order() {
        let op = Some(lnrpc::OutPoint { txid_bytes: vec![1, 2, 3], txid_str: String::new(), output_index: 4 });
        assert_eq!(display_txid(&op).unwrap(), ("030201".to_string(), 4));
    }
}
