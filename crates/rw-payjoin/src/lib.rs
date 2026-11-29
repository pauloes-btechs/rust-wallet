//! # rw-payjoin
//!
//! Payjoin sends (BIP 77, "async payjoin") for rust-wallet, built on
//! [rust-payjoin](https://github.com/payjoin/rust-payjoin) and LND's PSBT
//! surface (`walletrpc.WalletKit`: FundPsbt, FinalizePsbt, PublishTransaction,
//! ReleaseOutput).
//!
//! In a payjoin the receiver adds one of its own inputs to the payment. An
//! outside observer can no longer assume every input belongs to the payer
//! or that the "other" output is change, which breaks the common-input-
//! ownership heuristic chain analysis relies on.
//!
//! ```text
//!   fund + sign the original (= fallback) → persist → offer through the OHTTP relay → poll
//!     → proposal: restore our inputs' signing fields, LND signs → persist "publishing payjoin" → broadcast
//!     → no proposal by the deadline, or any payjoin failure:
//!         persist "publishing fallback" → broadcast the original
//! ```
//!
//! **The payment the user authorized always goes out**: as a payjoin when the
//! receiver cooperates, as the ordinary signed original otherwise. Both spend
//! the same inputs, so at most one can confirm. Every phase is persisted
//! before it is acted on, a restarted process resumes from the journal, and
//! it only ever re-broadcasts a transaction it already recorded.
//!
//! Privacy and safety rules:
//! * The sender talks only to the user-configured OHTTP relay; the relay
//!   sees the sender's IP but not the content, the directory sees content
//!   (encrypted to the receiver) but not the IP. There is no default relay.
//! * Output substitution is always disabled: the receiver cannot redirect
//!   or reduce the payment.
//! * A proposal without a receiver input is not sent as a "payjoin".
//! * Inputs stay leased in LND for 24 h past the deadline and are never
//!   released early once the original has been offered: the receiver holds
//!   a fully signed transaction it may broadcast.

#![forbid(unsafe_code)]

/// The `bitcoin` crate version rust-payjoin uses, for callers.
pub use bitcoin;

mod journal;
mod protocol;
mod psbt_ops;
mod restore;
mod sends;
mod uri;

#[cfg(feature = "http")]
mod http;

#[cfg(feature = "http")]
pub use http::ReqwestTransport;
pub use journal::{
    JournalError, Lease, MemoryJournal, PayjoinJournal, PayjoinRoute, PayjoinSendPhase, PayjoinSendRecord,
    SqliteJournal,
};
pub use protocol::{Bip77, EventLog, OfferOutcome, PayjoinProtocol, PayjoinSession, Transport};
pub use psbt_ops::{Finalized, FundRequest, Funded, PsbtOps, PublishError};
pub use restore::{restore_sender_inputs, RestoredProposal};
pub use rw_core::views::{PayjoinPhaseView, PayjoinSendView};
pub use sends::{
    view_of, PayjoinNotStarted, PayjoinSendRequest, PayjoinSends, PayjoinTiming, LABEL_PREFIX, LEASE_HOLD_SECS,
    TIMEOUT_SECS,
};
pub use uri::{parse_payjoin_uri, relay_url, PayjoinTarget};

/// `bitcoin`'s txid of a consensus-encoded transaction, in display order.
pub fn txid_of_raw_tx(raw: &[u8]) -> Result<String, bitcoin::consensus::encode::Error> {
    let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(raw)?;
    Ok(tx.compute_txid().to_string())
}
