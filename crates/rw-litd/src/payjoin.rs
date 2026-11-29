//! Payjoin (BIP 77) sends for [`crate::LitdBackend`]: the relay setting, the
//! send driver (created once the node's identity is known), and the guards
//! an on-chain send already has.

use crate::psbt::LndPsbtOps;
use rw_core::views::{PayjoinSendView, PayjoinSettingsView};
use rw_core::{ApiError, ApiResult, Network};
use rw_payjoin::{Bip77, PayjoinJournal, PayjoinProtocol, PayjoinSends, ReqwestTransport};
use std::sync::{Arc, OnceLock, RwLock};

pub type Protocol = Bip77<ReqwestTransport>;
pub type Sends = PayjoinSends<LndPsbtOps, Protocol>;

/// What the app provides to turn payjoin on.
#[derive(Clone)]
pub struct PayjoinConfig {
    /// Durable store for sends (may share the intent database file).
    pub journal: Arc<dyn PayjoinJournal>,
    /// The OHTTP relay origin. None: payjoin off until one is set.
    pub relay: Option<String>,
}

pub(crate) struct PayjoinService {
    journal: Arc<dyn PayjoinJournal>,
    relay: Arc<RwLock<Option<Arc<Protocol>>>>,
    sends: OnceLock<Sends>,
}

pub(crate) fn bitcoin_network(n: Network) -> rw_payjoin::bitcoin::Network {
    match n {
        Network::Mainnet => rw_payjoin::bitcoin::Network::Bitcoin,
        Network::Testnet => rw_payjoin::bitcoin::Network::Testnet,
        Network::Testnet4 => rw_payjoin::bitcoin::Network::Testnet4,
        Network::Signet => rw_payjoin::bitcoin::Network::Signet,
        Network::Regtest => rw_payjoin::bitcoin::Network::Regtest,
    }
}

fn protocol_for(relay: &str) -> ApiResult<Arc<Protocol>> {
    let url = rw_payjoin::relay_url(relay).map_err(ApiError::Invalid)?;
    let transport = ReqwestTransport::new().map_err(ApiError::Other)?;
    Ok(Arc::new(Bip77::new(url, transport)))
}

impl PayjoinService {
    pub(crate) fn new(cfg: PayjoinConfig) -> ApiResult<Self> {
        let protocol = cfg.relay.as_deref().filter(|r| !r.trim().is_empty()).map(protocol_for).transpose()?;
        Ok(Self { journal: cfg.journal, relay: Arc::new(RwLock::new(protocol)), sends: OnceLock::new() })
    }

    /// Create the driver for this node and resume its unfinished sends.
    pub(crate) fn start_for_node(&self, client: crate::LitdClient, network: Network, node: &str) -> usize {
        let relay = self.relay.clone();
        let sends = self.sends.get_or_init(|| {
            PayjoinSends::new(
                Arc::new(LndPsbtOps::new(client)),
                self.journal.clone(),
                move || relay.read().ok().and_then(|r| r.clone()),
                bitcoin_network(network),
                node,
            )
        });
        sends.resume_all().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not resume payjoin sends");
            0
        })
    }

    pub(crate) fn sends(&self) -> ApiResult<&Sends> {
        self.sends.get().ok_or(ApiError::Locked)
    }

    pub(crate) fn settings(&self) -> PayjoinSettingsView {
        let relay = self.relay.read().ok().and_then(|r| r.as_ref().map(|p| p.relay().to_string()));
        PayjoinSettingsView { relay: relay.map(|r| r.trim_end_matches('/').to_string()) }
    }

    /// Set or clear the relay. Running sends notice at their next poll and
    /// fall back rather than talk to a relay the user no longer wants.
    pub(crate) fn set_relay(&self, relay: Option<&str>) -> ApiResult<PayjoinSettingsView> {
        let next = relay.map(str::trim).filter(|r| !r.is_empty()).map(protocol_for).transpose()?;
        *self.relay.write().map_err(|e| ApiError::Other(e.to_string()))? = next;
        Ok(self.settings())
    }

    pub(crate) fn is_on(&self) -> bool {
        self.relay.read().map(|r| r.is_some()).unwrap_or(false)
    }

    pub(crate) fn list(&self) -> ApiResult<Vec<PayjoinSendView>> {
        match self.sends.get() {
            Some(s) => s.list().map_err(ApiError::Other),
            None => Ok(vec![]),
        }
    }

    pub(crate) fn unresolved(&self) -> ApiResult<Option<PayjoinSendView>> {
        Ok(self.list()?.into_iter().find(|v| !matches!(v.phase, rw_core::views::PayjoinPhaseView::Sent { .. })))
    }
}
