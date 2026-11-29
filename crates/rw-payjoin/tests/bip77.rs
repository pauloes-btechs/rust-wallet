//! The real protocol, end to end: our driver with [`Bip77`] and the reqwest
//! transport, a real rust-payjoin v2 *receiver*, and a real payjoin-mailroom
//! (one instance as directory, one as OHTTP relay). Keys and signatures are
//! real; only the chain is not (nothing here broadcasts to a network).
//!
//! ```sh
//! harness/regtest/scripts/payjoin-mailroom.sh install && harness/regtest/scripts/payjoin-mailroom.sh start
//! RW_PAYJOIN_DIRECTORY=http://127.0.0.1:18190 RW_PAYJOIN_RELAY=http://127.0.0.1:18191 \
//!   cargo test -p rw-payjoin --test bip77 -- --nocapture
//! ```
//! Skips (passes) when the variables are unset.

use bitcoin::hashes::Hash;
use bitcoin::key::{CompressedPublicKey, Secp256k1};
use bitcoin::psbt::Input;
use bitcoin::secp256k1::{Message, SecretKey};
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::{
    absolute, transaction, Address, Amount, Network, OutPoint, Psbt, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Txid, Witness,
};
use payjoin::persist::{InMemoryPersister, OptionalTransitionOutcome};
use payjoin::receive::v2::ReceiverBuilder;
use payjoin::receive::InputPair;
use payjoin::OhttpKeys;
use rw_payjoin::*;
use std::str::FromStr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Key {
    sk: SecretKey,
    pk: CompressedPublicKey,
}

impl Key {
    fn new(byte: u8) -> Self {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[byte; 32]).unwrap();
        let pk = CompressedPublicKey(sk.public_key(&secp));
        Self { sk, pk }
    }
    fn address(&self) -> Address {
        Address::p2wpkh(&self.pk, Network::Regtest)
    }
    fn spk(&self) -> ScriptBuf {
        self.address().script_pubkey()
    }
    /// Sign every unsigned P2WPKH input of ours (SIGHASH_ALL).
    fn sign(&self, psbt: &mut Psbt) {
        let secp = Secp256k1::new();
        let tx = psbt.unsigned_tx.clone();
        let mut cache = SighashCache::new(&tx);
        for (i, input) in psbt.inputs.iter_mut().enumerate() {
            let Some(utxo) = input.witness_utxo.clone() else { continue };
            if utxo.script_pubkey != self.spk() || input.final_script_witness.is_some() {
                continue;
            }
            let h = cache.p2wpkh_signature_hash(i, &utxo.script_pubkey, utxo.value, EcdsaSighashType::All).unwrap();
            let sig = secp.sign_ecdsa(&Message::from_digest(h.to_byte_array()), &self.sk);
            let sig = bitcoin::ecdsa::Signature { signature: sig, sighash_type: EcdsaSighashType::All };
            input.final_script_witness = Some(Witness::p2wpkh(&sig, &self.pk.0));
            input.partial_sigs.clear();
            input.sighash_type = None;
        }
    }
}

fn prevout(n: u8) -> OutPoint {
    OutPoint { txid: Txid::from_str(&format!("{:064x}", n)).unwrap(), vout: 0 }
}

/// Plays LND: funds from one fake UTXO, signs with a real key, records broadcasts.
struct KeyWallet {
    key: Key,
    published: Mutex<Vec<Transaction>>,
}

const UTXO_SAT: u64 = 1_000_000;

impl PsbtOps for KeyWallet {
    async fn fund_psbt(&self, req: FundRequest) -> Result<Funded, String> {
        let (addr, amount) = req.outputs.into_iter().next().unwrap();
        let payee = Address::from_str(&addr).unwrap().assume_checked();
        let fee = 200 * req.sat_per_vbyte;
        let tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: prevout(1),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![
                TxOut { value: Amount::from_sat(amount), script_pubkey: payee.script_pubkey() },
                TxOut { value: Amount::from_sat(UTXO_SAT - amount - fee), script_pubkey: self.key.spk() },
            ],
        };
        let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
        psbt.inputs[0] = Input {
            witness_utxo: Some(TxOut { value: Amount::from_sat(UTXO_SAT), script_pubkey: self.key.spk() }),
            sighash_type: Some(EcdsaSighashType::All.into()),
            ..Default::default()
        };
        Ok(Funded { psbt: psbt.serialize(), leases: vec![] })
    }
    async fn finalize_psbt(&self, raw: Vec<u8>) -> Result<Finalized, String> {
        let mut psbt = Psbt::deserialize(&raw).map_err(|e| e.to_string())?;
        if psbt.inputs.iter().any(|i| {
            i.witness_utxo.as_ref().is_some_and(|u| u.script_pubkey == self.key.spk())
                && i.sighash_type.is_none()
                && i.final_script_witness.is_none()
        }) {
            // What LND does without a sighash type: the restore step must prevent this.
            return Err("would sign with sighash 0x00".into());
        }
        self.key.sign(&mut psbt);
        let tx = psbt.clone().extract_tx().map_err(|e| e.to_string())?;
        Ok(Finalized { signed_psbt: psbt.serialize(), raw_tx: bitcoin::consensus::serialize(&tx) })
    }
    async fn publish(&self, raw: Vec<u8>, _label: String) -> Result<(), PublishError> {
        self.published.lock().unwrap().push(bitcoin::consensus::deserialize(&raw).unwrap());
        Ok(())
    }
    async fn release_leases(&self, _: Vec<Lease>) -> Result<(), String> {
        Ok(())
    }
}

fn endpoints() -> Option<(String, String)> {
    Some((std::env::var("RW_PAYJOIN_DIRECTORY").ok()?, std::env::var("RW_PAYJOIN_RELAY").ok()?))
}

async fn ohttp_keys(directory: &str) -> OhttpKeys {
    let bytes = reqwest::Client::new()
        .get(format!("{directory}/.well-known/ohttp-gateway"))
        .header("accept", "application/ohttp-keys")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    OhttpKeys::decode(&bytes).expect("directory OHTTP keys")
}

async fn post(url: String, ct: &'static str, body: Vec<u8>) -> Vec<u8> {
    reqwest::Client::new()
        .post(url)
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec()
}

/// A cooperative BIP 77 receiver that adds one input of its own.
async fn run_receiver(
    relay: String,
    receiver: payjoin::receive::v2::Receiver<payjoin::receive::v2::Initialized>,
    persister: InMemoryPersister<payjoin::receive::v2::SessionEvent>,
    key: Key,
) {
    let mut initialized = receiver;
    let unchecked = loop {
        let (req, ctx) = initialized.create_poll_request(relay.as_str()).unwrap();
        let resp = post(req.url, req.content_type, req.body).await;
        match initialized.process_response(&resp, ctx).save(&persister).unwrap() {
            OptionalTransitionOutcome::Progress(p) => break p,
            OptionalTransitionOutcome::Stasis(r) => initialized = r,
        }
    };
    let ours = key.spk();
    let proposal = unchecked
        .check_broadcast_suitability(None, |_| Ok(true))
        .save(&persister)
        .unwrap()
        .check_inputs_not_owned(&mut |_| Ok(false))
        .save(&persister)
        .unwrap()
        .check_no_inputs_seen_before(&mut |_| Ok(false))
        .save(&persister)
        .unwrap()
        .identify_receiver_outputs(&mut |s| Ok(s == ours.as_script()))
        .save(&persister)
        .unwrap()
        .commit_outputs()
        .save(&persister)
        .unwrap();
    let txin = TxIn {
        previous_output: prevout(9),
        script_sig: ScriptBuf::new(),
        sequence: Sequence::MAX,
        witness: Witness::new(),
    };
    let psbtin = Input {
        witness_utxo: Some(TxOut { value: Amount::from_sat(300_000), script_pubkey: key.spk() }),
        ..Default::default()
    };
    let signed = proposal
        .contribute_inputs(vec![InputPair::new(txin, psbtin, None).unwrap()])
        .unwrap()
        .commit_inputs()
        .save(&persister)
        .unwrap()
        .apply_fee_range(None, None)
        .save(&persister)
        .unwrap()
        .finalize_proposal(|psbt| {
            let mut p = psbt.clone();
            key.sign(&mut p);
            Ok(p)
        })
        .save(&persister)
        .unwrap();
    let (req, ctx) = signed.create_post_request(relay.as_str()).unwrap();
    let resp = post(req.url, req.content_type, req.body).await;
    signed.process_response(&resp, ctx).save(&persister).unwrap();
}

fn driver(
    wallet: Arc<KeyWallet>,
    journal: Arc<dyn PayjoinJournal>,
    relay: &str,
    clock_offset: Arc<AtomicI64>,
) -> PayjoinSends<KeyWallet, Bip77<ReqwestTransport>> {
    let proto = Arc::new(Bip77::new(relay_url(relay).unwrap(), ReqwestTransport::new().unwrap()));
    PayjoinSends::new(wallet, journal, move || Some(proto.clone()), Network::Regtest, "02node")
        .with_timing(PayjoinTiming { poll_interval: Duration::from_millis(200), retry: Duration::from_secs(1) })
        .with_clock(move || {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
                + clock_offset.load(Ordering::SeqCst)
        })
}

#[tokio::test]
async fn real_receiver_through_real_mailroom_produces_a_payjoin() {
    let Some((directory, relay)) = endpoints() else {
        eprintln!("RW_PAYJOIN_DIRECTORY / RW_PAYJOIN_RELAY not set; skipping");
        return;
    };
    let receiver_key = Key::new(7);
    let persister = InMemoryPersister::default();
    let receiver = ReceiverBuilder::new(receiver_key.address(), directory.as_str(), ohttp_keys(&directory).await)
        .unwrap()
        .with_amount(Amount::from_sat(50_000))
        .build()
        .save(&persister)
        .unwrap();
    let bip21 = receiver.pj_uri().to_string();
    let target = parse_payjoin_uri(&bip21, Network::Regtest).unwrap().expect("a BIP 77 URI");
    assert_eq!(target.amount, Some(Amount::from_sat(50_000)));
    let recv = tokio::spawn(run_receiver(relay.clone(), receiver, persister, receiver_key));

    let wallet = Arc::new(KeyWallet { key: Key::new(3), published: Mutex::default() });
    let journal: Arc<dyn PayjoinJournal> = Arc::new(MemoryJournal::default());
    let sends = driver(wallet.clone(), journal.clone(), &relay, Arc::default());
    let v = sends
        .start(PayjoinSendRequest {
            request_id: None,
            bip21,
            address: target.address.to_string(),
            amount_sat: 50_000,
            sat_per_vbyte: 2,
            timeout_secs: 60,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), sends.wait(&v.id)).await.expect("send finished");
    tokio::time::timeout(Duration::from_secs(5), recv).await.unwrap().unwrap();

    let r = journal.get(&v.id).unwrap().unwrap();
    let PayjoinSendPhase::Sent { route, txid, .. } = &r.phase else { panic!("{:?}", r.phase) };
    assert_eq!(*route, PayjoinRoute::Payjoin, "{:?}", r.phase);
    let published = wallet.published.lock().unwrap().clone();
    assert_eq!(published.len(), 1);
    let tx = &published[0];
    assert_eq!(&tx.compute_txid().to_string(), txid);
    assert_eq!(tx.input.len(), 2, "sender + receiver inputs");
    assert!(tx.input.iter().all(|i| !i.witness.is_empty()), "every input signed");
    let to_receiver = tx.output.iter().find(|o| o.script_pubkey == Key::new(7).spk()).unwrap();
    assert!(
        to_receiver.value >= Amount::from_sat(50_000 + 300_000) - Amount::from_sat(2_000),
        "receiver keeps its input value"
    );
    eprintln!("payjoin {txid}: {} inputs, {} outputs", tx.input.len(), tx.output.len());
}

#[tokio::test]
async fn silent_receiver_through_real_mailroom_falls_back() {
    let Some((directory, relay)) = endpoints() else {
        eprintln!("RW_PAYJOIN_DIRECTORY / RW_PAYJOIN_RELAY not set; skipping");
        return;
    };
    let receiver_key = Key::new(8);
    let receiver = ReceiverBuilder::new(receiver_key.address(), directory.as_str(), ohttp_keys(&directory).await)
        .unwrap()
        .build()
        .save(&InMemoryPersister::default())
        .unwrap();
    let bip21 = receiver.pj_uri().to_string();
    let wallet = Arc::new(KeyWallet { key: Key::new(4), published: Mutex::default() });
    let journal: Arc<dyn PayjoinJournal> = Arc::new(MemoryJournal::default());
    let offset = Arc::new(AtomicI64::new(0));
    let sends = driver(wallet.clone(), journal.clone(), &relay, offset.clone());
    let v = sends
        .start(PayjoinSendRequest {
            request_id: None,
            bip21,
            address: receiver_key.address().to_string(),
            amount_sat: 40_000,
            sat_per_vbyte: 2,
            timeout_secs: 30,
        })
        .await
        .unwrap();
    // Let it offer for real, then jump past the deadline.
    tokio::time::sleep(Duration::from_secs(2)).await;
    offset.store(120_000, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(60), sends.wait(&v.id)).await.expect("send finished");
    let r = journal.get(&v.id).unwrap().unwrap();
    assert!(matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, .. }), "{:?}", r.phase);
    assert!(r.sender_events.len() >= 2, "the original was really posted: {:?}", r.sender_events.len());
    let published = wallet.published.lock().unwrap().clone();
    assert_eq!(published[0].compute_txid().to_string(), r.fallback_txid);
}
