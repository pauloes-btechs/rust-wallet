//! A payjoin proposal carries the sender's inputs stripped of signing
//! metadata. rust-payjoin restores the UTXOs and derivations it saw in the
//! *original* PSBT, but we offer the signed original (finalization drops
//! derivations) and nothing restores the sighash type. LND's FinalizePsbt
//! then signs with sighash 0x00, which is invalid for segwit v0, and the
//! broadcast is refused (measured on regtest for Sovereign Wallet, LND
//! v0.21.x). As BIP 78 asks of senders, copy those fields back from our own
//! funded PSBT onto the matching inputs before LND signs. None of them is
//! covered by a signature, so the receiver's already-final inputs stay valid.

use bitcoin::{OutPoint, Psbt};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct RestoredProposal {
    pub psbt: Psbt,
    /// Inputs in the proposal that are not ours: the receiver's contribution.
    pub receiver_inputs: usize,
}

pub fn restore_sender_inputs(funded: &Psbt, mut proposal: Psbt) -> Result<RestoredProposal, String> {
    let ours: HashMap<OutPoint, &bitcoin::psbt::Input> =
        funded.unsigned_tx.input.iter().map(|i| i.previous_output).zip(funded.inputs.iter()).collect();
    let mut seen = HashSet::new();
    let mut receiver_inputs = 0;
    let outpoints: Vec<OutPoint> = proposal.unsigned_tx.input.iter().map(|i| i.previous_output).collect();
    for (op, input) in outpoints.iter().zip(proposal.inputs.iter_mut()) {
        let Some(original) = ours.get(op) else {
            receiver_inputs += 1;
            continue;
        };
        if !seen.insert(*op) {
            return Err("the proposal repeats one of our inputs".into());
        }
        if input.sighash_type.is_none() {
            input.sighash_type = original.sighash_type;
        }
        if input.bip32_derivation.is_empty() {
            input.bip32_derivation = original.bip32_derivation.clone();
        }
        if input.tap_key_origins.is_empty() {
            input.tap_key_origins = original.tap_key_origins.clone();
        }
        if input.tap_internal_key.is_none() {
            input.tap_internal_key = original.tap_internal_key;
        }
        if input.witness_utxo.is_none() {
            input.witness_utxo = original.witness_utxo.clone();
        }
        if input.non_witness_utxo.is_none() {
            input.non_witness_utxo = original.non_witness_utxo.clone();
        }
    }
    if seen.len() != ours.len() {
        return Err(format!("the proposal dropped {} of our inputs", ours.len() - seen.len()));
    }
    Ok(RestoredProposal { psbt: proposal, receiver_inputs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::psbt::PsbtSighashType;
    use bitcoin::{absolute, transaction, Amount, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness};
    use std::str::FromStr;

    fn op(n: u8) -> OutPoint {
        OutPoint { txid: Txid::from_str(&format!("{:064x}", n)).unwrap(), vout: n as u32 }
    }

    fn psbt(inputs: &[OutPoint]) -> Psbt {
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: inputs
                .iter()
                .map(|o| TxIn {
                    previous_output: *o,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![TxOut { value: Amount::from_sat(1000), script_pubkey: ScriptBuf::new() }],
        };
        Psbt::from_unsigned_tx(tx).unwrap()
    }

    #[test]
    fn copies_sighash_and_counts_receiver_inputs() {
        let mut funded = psbt(&[op(1), op(2)]);
        for i in funded.inputs.iter_mut() {
            i.sighash_type = Some(PsbtSighashType::from_u32(1));
        }
        let proposal = psbt(&[op(2), op(9), op(1)]);
        let r = restore_sender_inputs(&funded, proposal).unwrap();
        assert_eq!(r.receiver_inputs, 1);
        assert_eq!(r.psbt.inputs[0].sighash_type, Some(PsbtSighashType::from_u32(1)));
        assert_eq!(r.psbt.inputs[1].sighash_type, None, "the receiver's input is untouched");
        assert_eq!(r.psbt.inputs[2].sighash_type, Some(PsbtSighashType::from_u32(1)));
    }

    #[test]
    fn refuses_dropped_or_repeated_inputs() {
        let funded = psbt(&[op(1), op(2)]);
        assert!(restore_sender_inputs(&funded, psbt(&[op(1), op(9)])).unwrap_err().contains("dropped"));
        assert!(restore_sender_inputs(&funded, psbt(&[op(1), op(1), op(2)])).unwrap_err().contains("repeats"));
    }

    #[test]
    fn no_receiver_input_is_reported() {
        let funded = psbt(&[op(1)]);
        assert_eq!(restore_sender_inputs(&funded, psbt(&[op(1)])).unwrap().receiver_inputs, 0);
    }
}
