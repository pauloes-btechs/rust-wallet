//! The send driver against a fake node and a fake receiver. Every route the
//! payment can take is here; the rule under test throughout is that the
//! authorized payment goes out exactly once, as a payjoin or as the fallback.

use bitcoin::{
    absolute, transaction, Amount, OutPoint, Psbt, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Txid, Witness,
};
use rw_payjoin::*;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ADDR: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
const NODE: &str = "02aa";

fn op(n: u8) -> OutPoint {
    OutPoint { txid: Txid::from_str(&format!("{:064x}", n)).unwrap(), vout: 0 }
}

fn tx(inputs: &[OutPoint], marker: u64) -> Transaction {
    Transaction {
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
        output: vec![TxOut { value: Amount::from_sat(10_000 + marker), script_pubkey: ScriptBuf::new() }],
    }
}

fn psbt(inputs: &[OutPoint], marker: u64) -> Psbt {
    Psbt::from_unsigned_tx(tx(inputs, marker)).unwrap()
}

/// What the fake node does on publish, in order; default Ok.
#[derive(Default)]
struct FakeNode {
    funds: AtomicU32,
    releases: Mutex<Vec<Lease>>,
    finalize_fails: Mutex<bool>,
    publish_script: Mutex<Vec<Result<(), PublishError>>>,
    published: Mutex<Vec<(String, String)>>, // (txid, label)
}

impl PsbtOps for FakeNode {
    async fn fund_psbt(&self, req: FundRequest) -> Result<Funded, String> {
        assert!(req.lock_expiration_secs >= LEASE_HOLD_SECS, "inputs must stay leased past the deadline");
        self.funds.fetch_add(1, Ordering::SeqCst);
        Ok(Funded {
            psbt: psbt(&[op(1)], 0).serialize(),
            leases: vec![Lease { lock_id_hex: "aa".into(), txid: op(1).txid.to_string(), vout: 0 }],
        })
    }
    async fn finalize_psbt(&self, p: Vec<u8>) -> Result<Finalized, String> {
        if *self.finalize_fails.lock().unwrap() {
            return Err("wallet locked".into());
        }
        let parsed = Psbt::deserialize(&p).unwrap();
        Ok(Finalized { signed_psbt: p, raw_tx: bitcoin::consensus::serialize(&parsed.unsigned_tx) })
    }
    async fn publish(&self, raw: Vec<u8>, label: String) -> Result<(), PublishError> {
        let next = {
            let mut s = self.publish_script.lock().unwrap();
            if s.is_empty() {
                Ok(())
            } else {
                s.remove(0)
            }
        };
        if next.is_ok() {
            self.published.lock().unwrap().push((txid_of_raw_tx(&raw).unwrap(), label));
        }
        next
    }
    async fn release_leases(&self, leases: Vec<Lease>) -> Result<(), String> {
        self.releases.lock().unwrap().extend(leases);
        Ok(())
    }
}

#[derive(Clone)]
enum Receiver {
    /// Answer with a proposal after this many polls.
    Answers {
        after: u32,
        receiver_input: bool,
    },
    Silent,
    OfferFails,
}

struct FakeProtocol {
    relay: payjoin::Url,
    receiver: Receiver,
    opens: AtomicU32,
    resumes: AtomicU32,
}

struct FakeSession {
    receiver: Receiver,
    polls: u32,
    log: EventLog,
}

impl PayjoinSession for FakeSession {
    async fn offer(&mut self) -> Result<(), String> {
        match self.receiver {
            Receiver::OfferFails => Err("relay answered HTTP 502".into()),
            _ => self.log.append(serde_json::json!("posted")),
        }
    }
    async fn poll(&mut self) -> Result<OfferOutcome, String> {
        self.polls += 1;
        match self.receiver {
            Receiver::Answers { after, receiver_input } if self.polls > after => {
                let inputs = if receiver_input { vec![op(1), op(7)] } else { vec![op(1)] };
                Ok(OfferOutcome::Proposal(psbt(&inputs, 1)))
            }
            _ => Ok(OfferOutcome::Pending),
        }
    }
}

impl PayjoinProtocol for FakeProtocol {
    type Session = FakeSession;
    fn open(
        &self,
        _o: Psbt,
        _u: &str,
        _n: bitcoin::Network,
        _a: u64,
        _f: u64,
        log: EventLog,
    ) -> Result<FakeSession, String> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        log.append(serde_json::json!("created"))?;
        Ok(FakeSession { receiver: self.receiver.clone(), polls: 0, log })
    }
    fn resume(&self, log: EventLog) -> Result<Option<FakeSession>, String> {
        self.resumes.fetch_add(1, Ordering::SeqCst);
        Ok(Some(FakeSession { receiver: self.receiver.clone(), polls: 0, log }))
    }
    fn relay(&self) -> &payjoin::Url {
        &self.relay
    }
}

fn protocol(receiver: Receiver) -> Arc<FakeProtocol> {
    Arc::new(FakeProtocol {
        relay: payjoin::Url::parse("https://relay.example").unwrap(),
        receiver,
        opens: AtomicU32::new(0),
        resumes: AtomicU32::new(0),
    })
}

type Sends = PayjoinSends<FakeNode, FakeProtocol>;

fn sends(node: Arc<FakeNode>, journal: Arc<dyn PayjoinJournal>, p: Option<Arc<FakeProtocol>>) -> Sends {
    let start = tokio::time::Instant::now();
    PayjoinSends::new(node, journal, move || p.clone(), bitcoin::Network::Regtest, NODE)
        .with_timing(PayjoinTiming { poll_interval: Duration::from_secs(1), retry: Duration::from_secs(5) })
        .with_clock(move || 1_700_000_000_000 + start.elapsed().as_millis() as i64)
}

fn req(request_id: Option<&str>) -> PayjoinSendRequest {
    PayjoinSendRequest {
        request_id: request_id.map(String::from),
        bip21: format!("bitcoin:{ADDR}?pj=…"),
        address: ADDR.into(),
        amount_sat: 50_000,
        sat_per_vbyte: 2,
        timeout_secs: 60,
    }
}

async fn run(s: &Sends, journal: &Arc<dyn PayjoinJournal>, request_id: Option<&str>) -> PayjoinSendRecord {
    let v = s.start(req(request_id)).await.unwrap();
    s.wait(&v.id).await;
    journal.get(&v.id).unwrap().unwrap()
}

fn mem() -> Arc<dyn PayjoinJournal> {
    Arc::new(MemoryJournal::default())
}

#[tokio::test(start_paused = true)]
async fn cooperative_receiver_gets_a_payjoin() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Answers { after: 2, receiver_input: true })));
    let r = run(&s, &j, None).await;
    let PayjoinSendPhase::Sent { route, txid, reason } = &r.phase else { panic!("{:?}", r.phase) };
    assert_eq!((*route, reason.as_deref()), (PayjoinRoute::Payjoin, None));
    assert_ne!(txid, &r.fallback_txid, "a payjoin is a different transaction from the fallback");
    let published = node.published.lock().unwrap().clone();
    assert_eq!(published, vec![(txid.clone(), format!("{LABEL_PREFIX}{}", r.id))]);
    assert!(node.releases.lock().unwrap().is_empty(), "leases are never released once offered");
    assert_eq!(r.sender_events.len(), 2, "session events are journaled");
}

#[tokio::test(start_paused = true)]
async fn silent_receiver_gets_the_fallback_at_the_deadline() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    let r = run(&s, &j, None).await;
    let PayjoinSendPhase::Sent { route, txid, reason } = &r.phase else { panic!("{:?}", r.phase) };
    assert_eq!(*route, PayjoinRoute::Fallback);
    assert_eq!(txid, &r.fallback_txid);
    assert!(reason.as_deref().unwrap().contains("deadline"));
    assert_eq!(node.published.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn proposal_without_a_receiver_input_is_not_claimed_as_payjoin() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Answers { after: 0, receiver_input: false })));
    let r = run(&s, &j, None).await;
    assert!(
        matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, reason: Some(m), .. } if m.contains("input of its own"))
    );
}

#[tokio::test(start_paused = true)]
async fn any_protocol_error_falls_back() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::OfferFails)));
    let r = run(&s, &j, None).await;
    assert!(
        matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, reason: Some(m), .. } if m.contains("502"))
    );
}

#[tokio::test(start_paused = true)]
async fn refused_payjoin_falls_back_and_refused_fallback_needs_recovery() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    *node.publish_script.lock().unwrap() = vec![Err(PublishError::Refused("bad-txns".into()))];
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Answers { after: 0, receiver_input: true })));
    let r = run(&s, &j, None).await;
    assert!(matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, .. }), "{:?}", r.phase);

    let (node, j) = (Arc::new(FakeNode::default()), mem());
    *node.publish_script.lock().unwrap() = vec![Err(PublishError::Refused("insufficient fee".into()))];
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    let r = run(&s, &j, None).await;
    assert!(matches!(&r.phase, PayjoinSendPhase::NeedsRecovery { message } if message.contains("insufficient")));
    assert!(node.releases.lock().unwrap().is_empty(), "the receiver may still broadcast: coins stay leased");
}

#[tokio::test(start_paused = true)]
async fn unreachable_node_is_retried_with_the_same_transaction() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    *node.publish_script.lock().unwrap() =
        vec![Err(PublishError::Unreachable("eof".into())), Err(PublishError::Unreachable("eof".into()))];
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    let r = run(&s, &j, None).await;
    assert!(matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, .. }));
    let published = node.published.lock().unwrap().clone();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].0, r.fallback_txid);
}

#[tokio::test(start_paused = true)]
async fn retried_request_id_never_funds_twice() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    let a = s.start(req(Some("click-1"))).await.unwrap();
    let b = s.start(req(Some("click-1"))).await.unwrap();
    assert_eq!(a.id, b.id);
    assert_eq!(node.funds.load(Ordering::SeqCst), 1);
    s.wait(&a.id).await;
}

#[tokio::test(start_paused = true)]
async fn failed_start_releases_coins_and_journals_nothing() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    *node.finalize_fails.lock().unwrap() = true;
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    let e = s.start(req(None)).await.unwrap_err();
    assert!(e.0.contains("could not sign"), "{e}");
    assert_eq!(node.releases.lock().unwrap().len(), 1);
    assert!(j.list().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn no_relay_means_no_payjoin_and_nothing_funded() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), None);
    assert!(s.start(req(None)).await.unwrap_err().0.contains("no OHTTP relay"));
    assert_eq!(node.funds.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn bad_parameters_are_refused_before_funding() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
    for bad in [
        PayjoinSendRequest { timeout_secs: 5, ..req(None) },
        PayjoinSendRequest { sat_per_vbyte: 0, ..req(None) },
        PayjoinSendRequest { amount_sat: 0, ..req(None) },
    ] {
        assert!(s.start(bad).await.is_err());
    }
    assert_eq!(node.funds.load(Ordering::SeqCst), 0);
}

mod restart {
    use super::*;

    /// A record left awaiting the receiver, with session events: the new
    /// process resumes the session (never re-opens it) and finishes it.
    #[tokio::test(start_paused = true)]
    async fn awaiting_receiver_is_resumed_not_reopened() {
        let (node, j) = (Arc::new(FakeNode::default()), mem());
        let first = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
        let v = first.start(req(None)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        first.stop(); // "crash" while polling
        first.wait(&v.id).await;
        assert_eq!(j.get(&v.id).unwrap().unwrap().phase, PayjoinSendPhase::AwaitingReceiver);

        let p = protocol(Receiver::Answers { after: 0, receiver_input: true });
        let second = sends(node.clone(), j.clone(), Some(p.clone()));
        assert_eq!(second.resume_all().unwrap(), 1);
        second.wait(&v.id).await;
        assert_eq!((p.opens.load(Ordering::SeqCst), p.resumes.load(Ordering::SeqCst)), (0, 1));
        assert!(matches!(
            j.get(&v.id).unwrap().unwrap().phase,
            PayjoinSendPhase::Sent { route: PayjoinRoute::Payjoin, .. }
        ));
    }

    /// A record left "publishing": exactly that transaction goes out.
    #[tokio::test(start_paused = true)]
    async fn publishing_publishes_the_recorded_transaction() {
        let (node, j) = (Arc::new(FakeNode::default()), mem());
        let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
        let v = s.start(req(None)).await.unwrap();
        s.stop();
        s.wait(&v.id).await;
        let mut r = j.get(&v.id).unwrap().unwrap();
        r.phase = PayjoinSendPhase::Publishing {
            route: PayjoinRoute::Fallback,
            tx_hex: r.fallback_tx_hex.clone(),
            reason: None,
        };
        j.put(&r).unwrap();

        let again = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
        again.resume_all().unwrap();
        again.wait(&v.id).await;
        assert_eq!(
            node.published.lock().unwrap().clone().into_iter().map(|p| p.0).collect::<Vec<_>>(),
            vec![r.fallback_txid]
        );
    }

    /// Past the deadline on restart: no new contact with the relay.
    #[tokio::test(start_paused = true)]
    async fn expired_on_restart_goes_straight_to_fallback() {
        let (node, j) = (Arc::new(FakeNode::default()), mem());
        let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
        let v = s.start(req(None)).await.unwrap();
        s.stop();
        s.wait(&v.id).await;
        let mut r = j.get(&v.id).unwrap().unwrap();
        r.deadline = 0;
        j.put(&r).unwrap();
        let p = protocol(Receiver::Answers { after: 0, receiver_input: true });
        let again = sends(node.clone(), j.clone(), Some(p.clone()));
        again.resume_all().unwrap();
        again.wait(&v.id).await;
        assert_eq!(p.resumes.load(Ordering::SeqCst) + p.opens.load(Ordering::SeqCst), 0);
        assert!(matches!(
            j.get(&v.id).unwrap().unwrap().phase,
            PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, .. }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn another_nodes_sends_are_left_alone() {
        let (node, j) = (Arc::new(FakeNode::default()), mem());
        let s = sends(node.clone(), j.clone(), Some(protocol(Receiver::Silent)));
        let v = s.start(req(None)).await.unwrap();
        s.stop();
        s.wait(&v.id).await;
        let other = PayjoinSends::new(
            node.clone(),
            j.clone(),
            || Some(protocol(Receiver::Silent)),
            bitcoin::Network::Regtest,
            "03bb",
        );
        assert_eq!(other.resume_all().unwrap(), 0);
        assert!(other.list().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn changing_the_relay_mid_send_falls_back() {
    let (node, j) = (Arc::new(FakeNode::default()), mem());
    let current = Arc::new(Mutex::new(Some(protocol(Receiver::Silent))));
    let c = current.clone();
    let start = tokio::time::Instant::now();
    let s: Sends =
        PayjoinSends::new(node.clone(), j.clone(), move || c.lock().unwrap().clone(), bitcoin::Network::Regtest, NODE)
            .with_clock(move || 1_700_000_000_000 + start.elapsed().as_millis() as i64);
    let v = s.start(req(None)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    *current.lock().unwrap() = None;
    s.wait(&v.id).await;
    let r = j.get(&v.id).unwrap().unwrap();
    assert!(
        matches!(&r.phase, PayjoinSendPhase::Sent { route: PayjoinRoute::Fallback, reason: Some(m), .. } if m.contains("turned off")),
        "{:?}",
        r.phase
    );
}

#[test]
fn sqlite_journal_round_trips() {
    let j = SqliteJournal::in_memory().unwrap();
    let r = PayjoinSendRecord {
        id: "a".into(),
        request_id: Some("r".into()),
        node: NODE.into(),
        created_at: 1,
        deadline: 2,
        bip21: "bitcoin:x".into(),
        address: ADDR.into(),
        amount_sat: 3,
        sat_per_vbyte: 1,
        funded_psbt_hex: "00".into(),
        original_psbt_hex: "00".into(),
        fallback_tx_hex: "00".into(),
        fallback_txid: "t".into(),
        leases: vec![],
        sender_events: vec![serde_json::json!({"Created": 1})],
        phase: PayjoinSendPhase::NeedsRecovery { message: "m".into() },
    };
    j.put(&r).unwrap();
    assert_eq!(j.get("a").unwrap().unwrap(), r);
    assert_eq!(j.list().unwrap().len(), 1);
}
