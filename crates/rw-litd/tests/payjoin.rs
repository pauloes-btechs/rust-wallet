//! Live payjoin on the regtest harness: alice's real LND (FundPsbt,
//! FinalizePsbt, PublishTransaction) pays a real rust-payjoin receiver
//! through a real payjoin-mailroom, and bitcoind mines the result.
//!
//! ```sh
//! harness/regtest/scripts/bootstrap.sh && harness/regtest/scripts/payjoin-mailroom.sh install \
//!   && harness/regtest/scripts/payjoin-mailroom.sh start && source harness/regtest/.env.regtest
//! cargo test -p rw-litd --features regtest --test payjoin -- --test-threads=1 --nocapture
//! ```
//! REGTEST ONLY.

#![cfg(feature = "regtest")]

use payjoin::persist::{InMemoryPersister, OptionalTransitionOutcome};
use payjoin::receive::v2::ReceiverBuilder;
use payjoin::receive::InputPair;
use rw_core::views::*;
use rw_core::{MainnetPolicy, NodeApi};
use rw_litd::{ConnectConfig, LitdBackend, PayjoinConfig};
use rw_payjoin::bitcoin::hashes::Hash;
use rw_payjoin::bitcoin::key::{CompressedPublicKey, Secp256k1};
use rw_payjoin::bitcoin::psbt::Input;
use rw_payjoin::bitcoin::secp256k1::{Message, SecretKey};
use rw_payjoin::bitcoin::sighash::{EcdsaSighashType, SighashCache};
use rw_payjoin::bitcoin::{Address, Amount, Network, OutPoint, Psbt, ScriptBuf, Sequence, TxIn, TxOut, Txid, Witness};
use rw_payjoin::MemoryJournal;
use serde_json::{json, Value};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn cfg(who: &str) -> ConnectConfig {
    let e = |k: &str| env(&format!("RW_{who}_{k}")).unwrap_or_else(|| panic!("RW_{who}_{k} not set"));
    ConnectConfig {
        endpoint: e("ENDPOINT"),
        tls_cert: e("CERT").into(),
        macaroon: e("MACAROON").into(),
        mainnet: MainnetPolicy::Refuse,
    }
}

/// bitcoind JSON-RPC (harness credentials).
async fn rpc(wallet: Option<&str>, method: &str, params: Value) -> Value {
    let base = env("RW_BITCOIND_RPC").unwrap();
    let url = match wallet {
        Some(w) => format!("{base}/wallet/{w}"),
        None => base,
    };
    let r: Value = reqwest::Client::new()
        .post(url)
        .basic_auth("regtest", Some("regtest"))
        .json(&json!({"jsonrpc": "1.0", "id": "rw", "method": method, "params": params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r["error"].is_null(), "{method}: {}", r["error"]);
    r["result"].clone()
}

async fn mine(n: u32) {
    let addr = rpc(Some("miner"), "getnewaddress", json!([])).await;
    rpc(None, "generatetoaddress", json!([n, addr])).await;
}

struct Key {
    sk: SecretKey,
    pk: CompressedPublicKey,
}

impl Key {
    fn new(b: u8) -> Self {
        let sk = SecretKey::from_slice(&[b; 32]).unwrap();
        Self { sk, pk: CompressedPublicKey(sk.public_key(&Secp256k1::new())) }
    }
    fn address(&self) -> Address {
        Address::p2wpkh(&self.pk, Network::Regtest)
    }
    fn sign(&self, psbt: &mut Psbt) {
        let secp = Secp256k1::new();
        let tx = psbt.unsigned_tx.clone();
        let mut cache = SighashCache::new(&tx);
        let spk = self.address().script_pubkey();
        for (i, input) in psbt.inputs.iter_mut().enumerate() {
            let Some(utxo) = input.witness_utxo.clone() else { continue };
            if utxo.script_pubkey != spk || input.final_script_witness.is_some() {
                continue;
            }
            let h = cache.p2wpkh_signature_hash(i, &utxo.script_pubkey, utxo.value, EcdsaSighashType::All).unwrap();
            let sig = secp.sign_ecdsa(&Message::from_digest(h.to_byte_array()), &self.sk);
            let sig = rw_payjoin::bitcoin::ecdsa::Signature { signature: sig, sighash_type: EcdsaSighashType::All };
            input.final_script_witness = Some(Witness::p2wpkh(&sig, &self.pk.0));
        }
    }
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

#[tokio::test]
async fn alice_pays_a_payjoin_that_confirms_on_chain() {
    let (Some(directory), Some(relay)) = (env("RW_PAYJOIN_DIRECTORY"), env("RW_PAYJOIN_RELAY")) else {
        eprintln!("payjoin mailroom not configured; skipping");
        return;
    };
    let payjoin = PayjoinConfig { journal: Arc::new(MemoryJournal::default()), relay: Some(relay.clone()) };
    let (alice, _) =
        LitdBackend::open_with(&cfg("ALICE"), Arc::new(rw_payments::MemoryStore::default()), Some(payjoin))
            .await
            .unwrap();
    assert!(alice.capabilities().has(rw_core::Capability::Payjoin));

    // The receiver's own coin: a real UTXO, funded by alice and confirmed.
    let key = Key::new(42);
    let recv_addr = key.address();
    let fund = alice
        .send_onchain(&SendOnchainRequest {
            address: recv_addr.to_string(),
            amount_sat: 300_000,
            sat_per_vbyte: Some(2),
        })
        .await
        .unwrap();
    mine(1).await;
    let raw = rpc(None, "getrawtransaction", json!([fund.txid, true])).await;
    let spk_hex = hex::encode(recv_addr.script_pubkey().as_bytes());
    let vout = raw["vout"].as_array().unwrap().iter().find(|o| o["scriptPubKey"]["hex"] == spk_hex).unwrap();
    let receiver_utxo =
        OutPoint { txid: Txid::from_str(&fund.txid).unwrap(), vout: vout["n"].as_u64().unwrap() as u32 };
    let receiver_value = Amount::from_sat(300_000);
    tokio::time::sleep(Duration::from_secs(2)).await; // let LND see the block

    // A BIP 77 receiver session.
    let keys_bytes = reqwest::Client::new()
        .get(format!("{directory}/.well-known/ohttp-gateway"))
        .header("accept", "application/ohttp-keys")
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let persister = InMemoryPersister::default();
    let receiver =
        ReceiverBuilder::new(recv_addr.clone(), directory.as_str(), payjoin::OhttpKeys::decode(&keys_bytes).unwrap())
            .unwrap()
            .with_amount(Amount::from_sat(60_000))
            .build()
            .save(&persister)
            .unwrap();
    let bip21 = receiver.pj_uri().to_string();
    let relay_for_receiver = relay.clone();
    let recv_spk = recv_addr.script_pubkey();
    let recv = tokio::spawn(async move {
        let mut init = receiver;
        let unchecked = loop {
            let (req, ctx) = init.create_poll_request(relay_for_receiver.as_str()).unwrap();
            let resp = post(req.url, req.content_type, req.body).await;
            match init.process_response(&resp, ctx).save(&persister).unwrap() {
                OptionalTransitionOutcome::Progress(p) => break p,
                OptionalTransitionOutcome::Stasis(r) => init = r,
            }
        };
        let wants_inputs = unchecked
            .check_broadcast_suitability(None, |_| Ok(true))
            .save(&persister)
            .unwrap()
            .check_inputs_not_owned(&mut |_| Ok(false))
            .save(&persister)
            .unwrap()
            .check_no_inputs_seen_before(&mut |_| Ok(false))
            .save(&persister)
            .unwrap()
            .identify_receiver_outputs(&mut |s| Ok(s == recv_spk.as_script()))
            .save(&persister)
            .unwrap()
            .commit_outputs()
            .save(&persister)
            .unwrap();
        let txin = TxIn {
            previous_output: receiver_utxo,
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        };
        let psbtin = Input {
            witness_utxo: Some(TxOut { value: receiver_value, script_pubkey: recv_spk.clone() }),
            ..Default::default()
        };
        let proposal = wants_inputs
            .contribute_inputs(vec![InputPair::new(txin, psbtin, None).unwrap()])
            .unwrap()
            .commit_inputs()
            .save(&persister)
            .unwrap()
            .apply_fee_range(None, None)
            .save(&persister)
            .unwrap()
            .finalize_proposal(|p| {
                let mut p = p.clone();
                key.sign(&mut p);
                Ok(p)
            })
            .save(&persister)
            .unwrap();
        let (req, ctx) = proposal.create_post_request(relay_for_receiver.as_str()).unwrap();
        let resp = post(req.url, req.content_type, req.body).await;
        proposal.process_response(&resp, ctx).save(&persister).unwrap();
    });

    let req = PayjoinPayRequest {
        bip21,
        amount_sat: None,
        sat_per_vbyte: Some(2),
        timeout_secs: Some(120),
        request_id: Some("regtest-payjoin-1".into()),
    };
    let started = alice.pay_payjoin(&req).await.unwrap();
    // A retried click with the same request id is the same send.
    assert_eq!(alice.pay_payjoin(&req).await.unwrap().id, started.id);
    let done = tokio::time::timeout(Duration::from_secs(150), alice.wait_payjoin(&started.id))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), recv).await.unwrap().unwrap();
    let PayjoinPhaseView::Sent { route, txid, reason } = &done.phase else { panic!("{:?}", done.phase) };
    assert_eq!(route, "payjoin", "fell back: {reason:?}");
    assert_ne!(txid, &done.fallback_txid);

    mine(1).await;
    let tx = rpc(None, "getrawtransaction", json!([txid, true])).await;
    assert!(tx["confirmations"].as_u64().unwrap_or(0) >= 1, "payjoin confirmed");
    let vins = tx["vin"].as_array().unwrap();
    assert!(vins.len() >= 2, "alice's input(s) and the receiver's");
    assert!(
        vins.iter().any(|i| i["txid"] == fund.txid && i["vout"].as_u64() == Some(receiver_utxo.vout as u64)),
        "the receiver's coin is an input"
    );
    eprintln!("payjoin {txid} confirmed with {} inputs", vins.len());
}

#[tokio::test]
async fn silent_receiver_on_regtest_sends_the_fallback() {
    let (Some(directory), Some(relay)) = (env("RW_PAYJOIN_DIRECTORY"), env("RW_PAYJOIN_RELAY")) else {
        eprintln!("payjoin mailroom not configured; skipping");
        return;
    };
    let payjoin = PayjoinConfig { journal: Arc::new(MemoryJournal::default()), relay: Some(relay) };
    let (alice, _) =
        LitdBackend::open_with(&cfg("ALICE"), Arc::new(rw_payments::MemoryStore::default()), Some(payjoin))
            .await
            .unwrap();
    let bob = LitdBackend::open(&cfg("BOB"), Arc::new(rw_payments::MemoryStore::default())).await.unwrap().0;
    let addr = bob.new_address().await.unwrap().address;
    let keys = reqwest::Client::new()
        .get(format!("{directory}/.well-known/ohttp-gateway"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let receiver = ReceiverBuilder::new(
        Address::from_str(&addr).unwrap().assume_checked(),
        directory.as_str(),
        payjoin::OhttpKeys::decode(&keys).unwrap(),
    )
    .unwrap()
    .build()
    .save(&InMemoryPersister::default())
    .unwrap();
    let started = alice
        .pay_payjoin(&PayjoinPayRequest {
            bip21: receiver.pj_uri().to_string(),
            amount_sat: Some(25_000),
            sat_per_vbyte: Some(2),
            timeout_secs: Some(30),
            request_id: None,
        })
        .await
        .unwrap();
    let done = tokio::time::timeout(Duration::from_secs(120), alice.wait_payjoin(&started.id))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let PayjoinPhaseView::Sent { route, txid, .. } = &done.phase else { panic!("{:?}", done.phase) };
    assert_eq!(route, "fallback");
    assert_eq!(txid, &done.fallback_txid);
    mine(1).await;
    let tx = rpc(None, "getrawtransaction", json!([txid, true])).await;
    assert!(tx["confirmations"].as_u64().unwrap_or(0) >= 1, "fallback confirmed");
}
