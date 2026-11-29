//! The payjoin protocol as a port (so the send driver is testable with a
//! fake), and [`Bip77`]: the real implementation over rust-payjoin's v2
//! sender. rust-payjoin is sans-I/O: it builds OHTTP-encapsulated requests
//! and we carry them to the relay through a [`Transport`].

use bitcoin::{Amount, FeeRate, Psbt};
use payjoin::persist::{OptionalTransitionOutcome, SessionPersister};
use payjoin::send::v2::{
    replay_event_log, PollingForProposal, SendSession, Sender, SenderBuilder, SessionEvent, SessionOutcome,
    WithReplyKey,
};
use payjoin::Url;
use std::future::Future;
use std::sync::{Arc, Mutex};

/// Carries one OHTTP request to the relay and returns the response body.
pub trait Transport: Send + Sync {
    fn post(
        &self,
        url: String,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send;
}

/// Where the sender session's events live: loaded from, and appended to,
/// the send's journal record (the `persist` callback writes it durably).
#[derive(Clone)]
pub struct EventLog {
    events: Arc<Mutex<Vec<serde_json::Value>>>,
    persist: Arc<dyn Fn(Vec<serde_json::Value>) -> Result<(), String> + Send + Sync>,
}

impl EventLog {
    pub fn new(
        initial: Vec<serde_json::Value>,
        persist: impl Fn(Vec<serde_json::Value>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self { events: Arc::new(Mutex::new(initial)), persist: Arc::new(persist) }
    }

    /// Append one event durably (what rust-payjoin's persister calls).
    pub fn append(&self, value: serde_json::Value) -> Result<(), String> {
        let mut events = self.events.lock().map_err(|e| e.to_string())?;
        let mut next = events.clone();
        next.push(value);
        // Durable first, then visible: a failed write leaves no phantom event.
        (self.persist)(next.clone())?;
        *events = next;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.events.lock().map(|e| e.is_empty()).unwrap_or(true)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LogError(String);

impl SessionPersister for EventLog {
    type InternalStorageError = LogError;
    type SessionEvent = SessionEvent;

    fn save_event(&self, event: SessionEvent) -> Result<(), LogError> {
        let value = serde_json::to_value(&event).map_err(|e| LogError(e.to_string()))?;
        self.append(value).map_err(LogError)
    }

    fn load(&self) -> Result<Box<dyn Iterator<Item = SessionEvent>>, LogError> {
        let events = self.events.lock().map_err(|e| LogError(e.to_string()))?.clone();
        let parsed = events
            .into_iter()
            .map(serde_json::from_value::<SessionEvent>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| LogError(format!("unreadable payjoin session event: {e}")))?;
        Ok(Box::new(parsed.into_iter()))
    }

    fn close(&self) -> Result<(), LogError> {
        Ok(())
    }
}

/// What a poll returned.
#[derive(Debug)]
pub enum OfferOutcome {
    Proposal(Psbt),
    Pending,
}

pub trait PayjoinSession: Send {
    /// Post the original PSBT, unless this session already did.
    fn offer(&mut self) -> impl Future<Output = Result<(), String>> + Send;
    /// Ask once for the receiver's proposal.
    fn poll(&mut self) -> impl Future<Output = Result<OfferOutcome, String>> + Send;
}

pub trait PayjoinProtocol: Send + Sync {
    type Session: PayjoinSession;
    /// Start a session for the signed original.
    fn open(
        &self,
        original: Psbt,
        bip21: &str,
        network: bitcoin::Network,
        amount_sat: u64,
        min_fee_rate_sat_vb: u64,
        log: EventLog,
    ) -> Result<Self::Session, String>;
    /// Continue a session from its event log. `Ok(None)`: it cannot go on
    /// (closed or cancelled), so the caller falls back.
    fn resume(&self, log: EventLog) -> Result<Option<Self::Session>, String>;
    /// The relay this protocol talks to (a change ends running sends).
    fn relay(&self) -> &Url;
}

/// BIP 77 over rust-payjoin.
pub struct Bip77<T> {
    relay: Url,
    transport: Arc<T>,
}

impl<T: Transport> Bip77<T> {
    pub fn new(relay: Url, transport: T) -> Self {
        Self { relay, transport: Arc::new(transport) }
    }
}

enum State {
    Posting(Sender<WithReplyKey>),
    Polling(Sender<PollingForProposal>),
    Answered(Psbt),
    Gone,
}

pub struct Bip77Session<T> {
    state: State,
    relay: Url,
    transport: Arc<T>,
    log: EventLog,
}

impl<T: Transport> PayjoinProtocol for Bip77<T> {
    type Session = Bip77Session<T>;

    fn open(
        &self,
        original: Psbt,
        bip21: &str,
        network: bitcoin::Network,
        amount_sat: u64,
        min_fee_rate_sat_vb: u64,
        log: EventLog,
    ) -> Result<Self::Session, String> {
        let target = crate::uri::parse_payjoin_uri(bip21, network)?
            .ok_or_else(|| "the payment request has no BIP 77 payjoin endpoint".to_string())?;
        let pj = target.pj_param().ok_or("no BIP 77 parameters")?;
        let rate = FeeRate::from_sat_per_vb(min_fee_rate_sat_vb).ok_or("fee rate out of range")?;
        let amount = Some(Amount::from_sat(amount_sat));
        // Recommended: offer the receiver a fee contribution from our change
        // for its input. Without usable change, offer none (still a payjoin).
        let builder = || {
            SenderBuilder::from_parts(original.clone(), &pj, &target.address, amount)
                .always_disable_output_substitution()
        };
        let transition = match builder().build_recommended(rate) {
            Ok(t) => t,
            Err(_) => {
                builder().build_non_incentivizing(rate).map_err(|e| format!("cannot build the payjoin request: {e}"))?
            }
        };
        let sender = transition.save(&log).map_err(|e| format!("cannot record the payjoin session: {e}"))?;
        Ok(Bip77Session {
            state: State::Posting(sender),
            relay: self.relay.clone(),
            transport: self.transport.clone(),
            log,
        })
    }

    fn resume(&self, log: EventLog) -> Result<Option<Self::Session>, String> {
        let (session, _history) =
            replay_event_log(&log).map_err(|e| format!("cannot replay the payjoin session: {e}"))?;
        let state = match session {
            SendSession::WithReplyKey(s) => State::Posting(s),
            SendSession::PollingForProposal(s) => State::Polling(s),
            SendSession::Closed(SessionOutcome::Success(psbt)) => State::Answered(psbt),
            SendSession::PendingFallback(_) | SendSession::Closed(_) => return Ok(None),
        };
        Ok(Some(Bip77Session { state, relay: self.relay.clone(), transport: self.transport.clone(), log }))
    }

    fn relay(&self) -> &Url {
        &self.relay
    }
}

impl<T: Transport> PayjoinSession for Bip77Session<T> {
    async fn offer(&mut self) -> Result<(), String> {
        // Already posted (resumed while polling) or already answered.
        if !matches!(self.state, State::Posting(_)) {
            return Ok(());
        }
        let State::Posting(sender) = std::mem::replace(&mut self.state, State::Gone) else {
            unreachable!("checked above")
        };
        // A fresh encapsulation on every attempt: OHTTP requests are never replayed.
        let (req, ctx) = sender.create_v2_post_request(self.relay.as_str()).map_err(|e| e.to_string())?;
        let resp = self.transport.post(req.url, req.content_type, req.body).await?;
        let polling = sender.process_response(&resp, ctx).save(&self.log).map_err(|e| e.to_string())?;
        self.state = State::Polling(polling);
        Ok(())
    }

    async fn poll(&mut self) -> Result<OfferOutcome, String> {
        match std::mem::replace(&mut self.state, State::Gone) {
            State::Answered(psbt) => {
                self.state = State::Answered(psbt.clone());
                Ok(OfferOutcome::Proposal(psbt))
            }
            State::Polling(sender) => {
                let (req, ctx) = sender.create_poll_request(self.relay.as_str()).map_err(|e| e.to_string())?;
                let resp = self.transport.post(req.url, req.content_type, req.body).await?;
                match sender.process_response(&resp, ctx).save(&self.log).map_err(|e| e.to_string())? {
                    OptionalTransitionOutcome::Progress(psbt) => {
                        self.state = State::Answered(psbt.clone());
                        Ok(OfferOutcome::Proposal(psbt))
                    }
                    OptionalTransitionOutcome::Stasis(sender) => {
                        self.state = State::Polling(sender);
                        Ok(OfferOutcome::Pending)
                    }
                }
            }
            State::Posting(s) => {
                self.state = State::Posting(s);
                Err("poll before offer".into())
            }
            State::Gone => Err("the payjoin session ended".into()),
        }
    }
}
