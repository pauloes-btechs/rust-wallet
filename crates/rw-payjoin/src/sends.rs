//! The payjoin send driver (a port of Sovereign Wallet's `PayjoinSends`).

use crate::journal::{PayjoinJournal, PayjoinRoute, PayjoinSendPhase, PayjoinSendRecord};
use crate::protocol::{EventLog, OfferOutcome, PayjoinProtocol, PayjoinSession};
use crate::psbt_ops::{FundRequest, PsbtOps, PublishError};
use crate::restore::restore_sender_inputs;
use bitcoin::Psbt;
use rw_core::views::{PayjoinPhaseView, PayjoinSendView};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Receiver wait bounds, seconds.
pub const TIMEOUT_SECS: (u32, u32, u32) = (30, 3600, 300); // (min, max, default)

/// How long LND holds the inputs past the deadline. The receiver keeps a
/// fully signed original it can broadcast at any time, so the coins must not
/// fund anything else while the outcome is open, including after a refused
/// broadcast (needs-recovery). They are never released early.
pub const LEASE_HOLD_SECS: u64 = 24 * 60 * 60;

/// Label prefix for transactions this module publishes.
pub const LABEL_PREFIX: &str = "rw-payjoin:";

#[derive(Clone, Debug)]
pub struct PayjoinSendRequest {
    pub request_id: Option<String>,
    pub bip21: String,
    /// Already checked by the caller against the wallet's send guards.
    pub address: String,
    pub amount_sat: u64,
    pub sat_per_vbyte: u64,
    pub timeout_secs: u32,
}

/// A failure before anything was persisted or offered: no payment can result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("payjoin not started: {0}")]
pub struct PayjoinNotStarted(pub String);

#[derive(Clone, Copy, Debug)]
pub struct PayjoinTiming {
    pub poll_interval: Duration,
    /// Wait before retrying after the node or the journal was unreachable.
    pub retry: Duration,
}

impl Default for PayjoinTiming {
    fn default() -> Self {
        Self { poll_interval: Duration::from_secs(1), retry: Duration::from_secs(30) }
    }
}

fn route_name(r: PayjoinRoute) -> String {
    match r {
        PayjoinRoute::Payjoin => "payjoin".into(),
        PayjoinRoute::Fallback => "fallback".into(),
    }
}

pub fn view_of(r: &PayjoinSendRecord) -> PayjoinSendView {
    let phase = match &r.phase {
        PayjoinSendPhase::AwaitingReceiver => PayjoinPhaseView::AwaitingReceiver,
        PayjoinSendPhase::Publishing { route, reason, .. } => {
            PayjoinPhaseView::Publishing { route: route_name(*route), reason: reason.clone() }
        }
        PayjoinSendPhase::Sent { route, txid, reason } => {
            PayjoinPhaseView::Sent { route: route_name(*route), txid: txid.clone(), reason: reason.clone() }
        }
        PayjoinSendPhase::NeedsRecovery { message } => PayjoinPhaseView::NeedsRecovery { message: message.clone() },
    };
    PayjoinSendView {
        id: r.id.clone(),
        created_at: r.created_at,
        deadline: r.deadline,
        address: r.address.clone(),
        amount_sat: r.amount_sat,
        fallback_txid: r.fallback_txid.clone(),
        phase,
    }
}

type ProtocolFn<P> = Arc<dyn Fn() -> Option<Arc<P>> + Send + Sync>;
type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Drives payjoin sends. Cheap to clone (all state is shared).
pub struct PayjoinSends<O, P> {
    ops: Arc<O>,
    journal: Arc<dyn PayjoinJournal>,
    /// The current protocol (relay), or None when payjoin is off.
    protocol: ProtocolFn<P>,
    network: bitcoin::Network,
    node: String,
    now: Clock,
    timing: PayjoinTiming,
    running: Arc<Mutex<HashSet<String>>>,
    start_lock: Arc<tokio::sync::Mutex<()>>,
    stopped: Arc<AtomicBool>,
}

impl<O, P> Clone for PayjoinSends<O, P> {
    fn clone(&self) -> Self {
        Self {
            ops: self.ops.clone(),
            journal: self.journal.clone(),
            protocol: self.protocol.clone(),
            network: self.network,
            node: self.node.clone(),
            now: self.now.clone(),
            timing: self.timing,
            running: self.running.clone(),
            start_lock: self.start_lock.clone(),
            stopped: self.stopped.clone(),
        }
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl<O, P> PayjoinSends<O, P>
where
    O: PsbtOps + 'static,
    P: PayjoinProtocol + 'static,
    P::Session: 'static,
{
    pub fn new(
        ops: Arc<O>,
        journal: Arc<dyn PayjoinJournal>,
        protocol: impl Fn() -> Option<Arc<P>> + Send + Sync + 'static,
        network: bitcoin::Network,
        node: impl Into<String>,
    ) -> Self {
        Self {
            ops,
            journal,
            protocol: Arc::new(protocol),
            network,
            node: node.into(),
            now: Arc::new(now_millis),
            timing: PayjoinTiming::default(),
            running: Arc::default(),
            start_lock: Arc::default(),
            stopped: Arc::default(),
        }
    }

    pub fn with_timing(mut self, timing: PayjoinTiming) -> Self {
        self.timing = timing;
        self
    }

    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    /// Fund and sign the fallback, persist it, then negotiate in the
    /// background. A retried request with the same `request_id` returns the
    /// existing send instead of funding a second payment.
    pub async fn start(&self, req: PayjoinSendRequest) -> Result<PayjoinSendView, PayjoinNotStarted> {
        let _serialized = self.start_lock.lock().await;
        if let Some(rid) = &req.request_id {
            let existing = self.journal.list().map_err(|e| PayjoinNotStarted(e.to_string()))?;
            if let Some(r) = existing.into_iter().find(|r| r.request_id.as_deref() == Some(rid.as_str())) {
                return Ok(view_of(&r));
            }
        }
        self.start_once(req).await
    }

    async fn start_once(&self, req: PayjoinSendRequest) -> Result<PayjoinSendView, PayjoinNotStarted> {
        let nope = |m: &str| Err(PayjoinNotStarted(m.to_string()));
        if self.stopped.load(Ordering::SeqCst) {
            return nope("the wallet is shutting down");
        }
        if (self.protocol)().is_none() {
            return nope("payjoin is off: no OHTTP relay is configured");
        }
        let (min, max, _) = TIMEOUT_SECS;
        if !(min..=max).contains(&req.timeout_secs) {
            return Err(PayjoinNotStarted(format!("timeout must be {min}–{max} seconds")));
        }
        if req.sat_per_vbyte < 1 {
            return nope("fee rate must be at least 1 sat/vB");
        }
        if req.amount_sat == 0 {
            return nope("amount must be greater than zero");
        }
        let funded = self
            .ops
            .fund_psbt(FundRequest {
                outputs: BTreeMap::from([(req.address.clone(), req.amount_sat)]),
                sat_per_vbyte: req.sat_per_vbyte,
                min_confs: 1,
                lock_expiration_secs: req.timeout_secs as u64 + LEASE_HOLD_SECS,
            })
            .await
            .map_err(|e| PayjoinNotStarted(format!("the node could not fund the payment: {e}")))?;

        // Nothing has been offered yet: on any failure until the record is
        // written, release the coins.
        let abandon = |what: String| {
            let ops = self.ops.clone();
            let leases = funded.leases.clone();
            async move {
                if let Err(e) = ops.release_leases(leases).await {
                    tracing::warn!(error = %e, "payjoin: releasing leases after an aborted start failed");
                }
                PayjoinNotStarted(what)
            }
        };
        let signed = match self.ops.finalize_psbt(funded.psbt.clone()).await {
            Ok(s) => s,
            Err(e) => return Err(abandon(format!("the node could not sign the payment: {e}")).await),
        };
        let fallback_txid = match crate::txid_of_raw_tx(&signed.raw_tx) {
            Ok(t) => t,
            Err(e) => return Err(abandon(format!("the node returned an unreadable transaction: {e}")).await),
        };
        let created_at = (self.now)();
        let record = PayjoinSendRecord {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: req.request_id.clone(),
            node: self.node.clone(),
            created_at,
            deadline: created_at + req.timeout_secs as i64 * 1000,
            bip21: req.bip21,
            address: req.address,
            amount_sat: req.amount_sat,
            sat_per_vbyte: req.sat_per_vbyte,
            funded_psbt_hex: hex::encode(&funded.psbt),
            original_psbt_hex: hex::encode(&signed.signed_psbt),
            fallback_tx_hex: hex::encode(&signed.raw_tx),
            fallback_txid,
            leases: funded.leases.clone(),
            sender_events: vec![],
            phase: PayjoinSendPhase::AwaitingReceiver,
        };
        if let Err(e) = self.journal.put(&record) {
            return Err(abandon(format!("the send could not be recorded: {e}")).await);
        }
        self.spawn(record.id.clone());
        Ok(view_of(&record))
    }

    /// Continue every send of this node a previous process left unfinished.
    pub fn resume_all(&self) -> Result<usize, String> {
        let mut n = 0;
        for r in self.journal.list().map_err(|e| e.to_string())? {
            if r.node == self.node && r.phase.is_open() {
                self.spawn(r.id);
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn get(&self, id: &str) -> Result<Option<PayjoinSendView>, String> {
        Ok(self.journal.get(id).map_err(|e| e.to_string())?.map(|r| view_of(&r)))
    }

    /// This node's sends, newest first.
    pub fn list(&self) -> Result<Vec<PayjoinSendView>, String> {
        let mut v: Vec<_> = self
            .journal
            .list()
            .map_err(|e| e.to_string())?
            .iter()
            .filter(|r| r.node == self.node)
            .map(view_of)
            .collect();
        v.reverse();
        Ok(v)
    }

    /// Stop driving sends. Records stay as they are; the next process resumes them.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.running.lock().map(|r| r.contains(id)).unwrap_or(false)
    }

    /// Wait until the send is no longer being driven (it finished, or stopped).
    pub async fn wait(&self, id: &str) {
        while self.is_running(id) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn spawn(&self, id: String) {
        {
            let mut running = self.running.lock().expect("running set");
            if !running.insert(id.clone()) {
                return;
            }
        }
        let this = self.clone();
        tokio::spawn(async move {
            while !this.stopped.load(Ordering::SeqCst) {
                match this.drive(&id).await {
                    Ok(()) => break,
                    Err(e) => {
                        // The journal could not be read or written. Retry from
                        // whatever phase it last holds, as a restart would.
                        tracing::warn!(send = %id, error = %e, "payjoin send paused, retrying");
                        tokio::time::sleep(this.timing.retry).await;
                    }
                }
            }
            if let Ok(mut r) = this.running.lock() {
                r.remove(&id);
            }
        });
    }

    fn load(&self, id: &str) -> Result<PayjoinSendRecord, String> {
        self.journal.get(id).map_err(|e| e.to_string())?.ok_or_else(|| format!("payjoin send {id} vanished"))
    }

    /// Move to `phase`, re-reading the record first so session events
    /// appended meanwhile are kept.
    fn transition(&self, id: &str, phase: PayjoinSendPhase) -> Result<PayjoinSendRecord, String> {
        let mut r = self.load(id)?;
        r.phase = phase;
        self.journal.put(&r).map_err(|e| e.to_string())?;
        Ok(r)
    }

    fn fallback(&self, id: &str, reason: impl Into<String>) -> Result<PayjoinSendRecord, String> {
        let r = self.load(id)?;
        let reason = reason.into();
        tracing::info!(send = %id, %reason, "payjoin: sending the fallback");
        self.transition(
            id,
            PayjoinSendPhase::Publishing {
                route: PayjoinRoute::Fallback,
                tx_hex: r.fallback_tx_hex,
                reason: Some(reason),
            },
        )
    }

    async fn drive(&self, id: &str) -> Result<(), String> {
        while !self.stopped.load(Ordering::SeqCst) {
            let record = self.load(id)?;
            match &record.phase {
                PayjoinSendPhase::AwaitingReceiver => {
                    let next = self.negotiate(record).await?;
                    if next.phase == PayjoinSendPhase::AwaitingReceiver {
                        return Ok(()); // stopped while waiting; resumed next run
                    }
                }
                PayjoinSendPhase::Publishing { route, tx_hex, reason } => {
                    match self.publish(id, *route, tx_hex, reason.clone()).await {
                        Ok(_) => {}
                        Err(PublishError::Unreachable(e)) => {
                            // The record still says "publishing" this exact
                            // transaction: retrying can only ever send it once.
                            tracing::warn!(send = %id, error = %e, "payjoin: node unreachable, will publish again");
                            tokio::time::sleep(self.timing.retry).await;
                        }
                        Err(PublishError::Refused(e)) => return Err(format!("journal write after refusal: {e}")),
                    }
                }
                _ => return Ok(()),
            }
        }
        Ok(())
    }

    async fn negotiate(&self, record: PayjoinSendRecord) -> Result<PayjoinSendRecord, String> {
        let id = record.id.clone();
        let Some(protocol) = (self.protocol)() else {
            return self.fallback(&id, "payjoin was turned off before the receiver answered");
        };
        // Resumed after the deadline: offering again would only add egress.
        if (self.now)() >= record.deadline {
            return self.fallback(&id, "the receiver did not answer before the deadline");
        }
        let journal = self.journal.clone();
        let log_id = id.clone();
        let log = EventLog::new(record.sender_events.clone(), move |events| {
            let mut r = journal.get(&log_id).map_err(|e| e.to_string())?.ok_or("record vanished")?;
            r.sender_events = events;
            journal.put(&r).map_err(|e| e.to_string())
        });
        let relay = protocol.relay().clone();

        let proposal: Result<Option<Psbt>, String> = async {
            let original = Psbt::deserialize(&hex::decode(&record.original_psbt_hex).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            let mut session = if log.is_empty() {
                protocol.open(original, &record.bip21, self.network, record.amount_sat, record.sat_per_vbyte, log)?
            } else {
                match protocol.resume(log)? {
                    Some(s) => s,
                    None => return Err("the payjoin session could not be resumed".to_string()),
                }
            };
            session.offer().await?;
            while (self.now)() < record.deadline && !self.stopped.load(Ordering::SeqCst) {
                // Turning payjoin off or changing the relay ends this send's
                // contact with the old relay at once.
                if (self.protocol)().map(|p| p.relay().clone()) != Some(relay.clone()) {
                    return Err("the payjoin relay was changed or turned off before the receiver answered".into());
                }
                match session.poll().await? {
                    OfferOutcome::Proposal(p) => return Ok(Some(p)),
                    OfferOutcome::Pending => tokio::time::sleep(self.timing.poll_interval).await,
                }
            }
            Ok(None)
        }
        .await;

        let proposal = match proposal {
            Ok(p) => p,
            Err(e) if e.contains("relay was changed") => return self.fallback(&id, e),
            Err(e) => return self.fallback(&id, format!("payjoin failed: {e}")),
        };
        let Some(proposal) = proposal else {
            // Shutting down is not the receiver failing to answer: leave the
            // send waiting; the next process resumes polling until the deadline.
            if self.stopped.load(Ordering::SeqCst) && (self.now)() < record.deadline {
                return self.load(&id);
            }
            return self.fallback(&id, "the receiver did not answer before the deadline");
        };

        let funded = match hex::decode(&record.funded_psbt_hex)
            .map_err(|e| e.to_string())
            .and_then(|b| Psbt::deserialize(&b).map_err(|e| e.to_string()))
        {
            Ok(p) => p,
            Err(e) => return self.fallback(&id, format!("our funded PSBT is unreadable: {e}")),
        };
        let restored = match restore_sender_inputs(&funded, proposal) {
            Ok(r) => r,
            Err(e) => return self.fallback(&id, format!("the receiver's proposal is unusable: {e}")),
        };
        // A proposal without a receiver input is not a payjoin: send the
        // original rather than claim a privacy gain that did not happen.
        if restored.receiver_inputs == 0 {
            return self.fallback(&id, "the receiver did not add an input of its own");
        }
        let signed = match self.ops.finalize_psbt(restored.psbt.serialize()).await {
            Ok(s) => s,
            Err(e) => return self.fallback(&id, format!("the node could not sign the receiver's proposal: {e}")),
        };
        self.transition(
            &id,
            PayjoinSendPhase::Publishing {
                route: PayjoinRoute::Payjoin,
                tx_hex: hex::encode(signed.raw_tx),
                reason: None,
            },
        )
    }

    async fn publish(
        &self,
        id: &str,
        route: PayjoinRoute,
        tx_hex: &str,
        reason: Option<String>,
    ) -> Result<PayjoinSendRecord, PublishError> {
        let raw = hex::decode(tx_hex).map_err(|e| PublishError::Refused(e.to_string()))?;
        let txid = crate::txid_of_raw_tx(&raw).map_err(|e| PublishError::Refused(e.to_string()))?;
        let journal_err = |e: String| PublishError::Unreachable(format!("journal: {e}"));
        match self.ops.publish(raw, format!("{LABEL_PREFIX}{id}")).await {
            Ok(()) => self.transition(id, PayjoinSendPhase::Sent { route, txid, reason }).map_err(journal_err),
            Err(PublishError::Refused(msg)) => match route {
                PayjoinRoute::Payjoin => {
                    self.fallback(id, format!("the node refused the payjoin transaction: {msg}")).map_err(journal_err)
                }
                // The coins stay leased: the receiver holds this signed
                // transaction and can still broadcast it.
                PayjoinRoute::Fallback => {
                    self.transition(id, PayjoinSendPhase::NeedsRecovery { message: msg }).map_err(journal_err)
                }
            },
            Err(e) => Err(e),
        }
    }
}
