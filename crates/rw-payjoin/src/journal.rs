//! Durable record of every payjoin send. A record is written before each
//! step it describes is taken, so a restarted process can always continue.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub lock_id_hex: String,
    /// Display-order txid.
    pub txid: String,
    pub vout: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PayjoinRoute {
    Payjoin,
    Fallback,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PayjoinSendPhase {
    /// The original was offered (or is about to be); polling for a proposal.
    AwaitingReceiver,
    /// This exact transaction is to be broadcast. Retrying can only ever
    /// publish it once more, never a different payment.
    Publishing {
        route: PayjoinRoute,
        tx_hex: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Sent {
        route: PayjoinRoute,
        txid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The fallback was refused by the node. The coins stay leased; a human
    /// decides (the receiver may still broadcast the original it holds).
    NeedsRecovery { message: String },
}

impl PayjoinSendPhase {
    pub fn is_open(&self) -> bool {
        matches!(self, PayjoinSendPhase::AwaitingReceiver | PayjoinSendPhase::Publishing { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayjoinSendRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Identity pubkey of the node that funded it; only that node resumes it.
    pub node: String,
    /// Unix millis.
    pub created_at: i64,
    pub deadline: i64,
    pub bip21: String,
    pub address: String,
    pub amount_sat: u64,
    pub sat_per_vbyte: u64,
    /// Unsigned, with our derivations: the source for restoring them on the proposal.
    pub funded_psbt_hex: String,
    /// Signed original, as offered to the receiver.
    pub original_psbt_hex: String,
    pub fallback_tx_hex: String,
    pub fallback_txid: String,
    pub leases: Vec<Lease>,
    /// rust-payjoin's sender session events, in order (opaque JSON).
    pub sender_events: Vec<serde_json::Value>,
    pub phase: PayjoinSendPhase,
}

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("payjoin journal I/O: {0}")]
    Io(String),
    #[error("payjoin journal data is corrupt: {0}")]
    Corrupt(String),
}

fn io(e: impl std::fmt::Display) -> JournalError {
    JournalError::Io(e.to_string())
}

/// `put` must be durable when it returns.
pub trait PayjoinJournal: Send + Sync {
    fn put(&self, record: &PayjoinSendRecord) -> Result<(), JournalError>;
    fn get(&self, id: &str) -> Result<Option<PayjoinSendRecord>, JournalError>;
    /// Oldest first.
    fn list(&self) -> Result<Vec<PayjoinSendRecord>, JournalError>;
}

impl<T: PayjoinJournal + ?Sized> PayjoinJournal for std::sync::Arc<T> {
    fn put(&self, r: &PayjoinSendRecord) -> Result<(), JournalError> {
        (**self).put(r)
    }
    fn get(&self, id: &str) -> Result<Option<PayjoinSendRecord>, JournalError> {
        (**self).get(id)
    }
    fn list(&self) -> Result<Vec<PayjoinSendRecord>, JournalError> {
        (**self).list()
    }
}

/// Insertion counter + records keyed by id (with their insertion order).
type Seqd = (u64, BTreeMap<String, (u64, PayjoinSendRecord)>);

#[derive(Default)]
pub struct MemoryJournal {
    inner: Mutex<Seqd>,
}

impl PayjoinJournal for MemoryJournal {
    fn put(&self, r: &PayjoinSendRecord) -> Result<(), JournalError> {
        let mut g = self.inner.lock().map_err(io)?;
        let seq = match g.1.get(&r.id) {
            Some((s, _)) => *s,
            None => {
                g.0 += 1;
                g.0
            }
        };
        g.1.insert(r.id.clone(), (seq, r.clone()));
        Ok(())
    }
    fn get(&self, id: &str) -> Result<Option<PayjoinSendRecord>, JournalError> {
        Ok(self.inner.lock().map_err(io)?.1.get(id).map(|(_, r)| r.clone()))
    }
    fn list(&self) -> Result<Vec<PayjoinSendRecord>, JournalError> {
        let g = self.inner.lock().map_err(io)?;
        let mut v: Vec<_> = g.1.values().cloned().collect();
        v.sort_by_key(|(s, _)| *s);
        Ok(v.into_iter().map(|(_, r)| r).collect())
    }
}

/// SQLite (WAL, `synchronous=FULL`). Can share the file with the intent journal.
pub struct SqliteJournal {
    conn: Mutex<Connection>,
}

impl SqliteJournal {
    /// Opens the SQLCipher-encrypted journal (see `rw_payments::db`).
    pub fn open(path: impl AsRef<Path>, key: &rw_payments::db::DbKey) -> Result<Self, JournalError> {
        Self::init(rw_payments::db::open_encrypted(path.as_ref(), key).map_err(io)?)
    }

    pub fn in_memory() -> Result<Self, JournalError> {
        Self::init(Connection::open_in_memory().map_err(io)?)
    }

    fn init(conn: Connection) -> Result<Self, JournalError> {
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(io)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS payjoin_sends (
               seq    INTEGER PRIMARY KEY AUTOINCREMENT,
               id     TEXT NOT NULL UNIQUE,
               phase  TEXT NOT NULL,
               body   TEXT NOT NULL
             );",
        )
        .map_err(io)?;
        Ok(Self { conn: Mutex::new(conn) })
    }
}

fn decode(body: String) -> Result<PayjoinSendRecord, JournalError> {
    serde_json::from_str(&body).map_err(|e| JournalError::Corrupt(e.to_string()))
}

impl PayjoinJournal for SqliteJournal {
    fn put(&self, r: &PayjoinSendRecord) -> Result<(), JournalError> {
        let body = serde_json::to_string(r).map_err(io)?;
        let phase = serde_json::to_value(&r.phase).map_err(io)?;
        let kind = phase.get("kind").and_then(|k| k.as_str()).unwrap_or_default().to_string();
        self.conn
            .lock()
            .map_err(io)?
            .execute(
                "INSERT INTO payjoin_sends (id, phase, body) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET phase = excluded.phase, body = excluded.body",
                params![r.id, kind, body],
            )
            .map_err(io)?;
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Option<PayjoinSendRecord>, JournalError> {
        let conn = self.conn.lock().map_err(io)?;
        conn.query_row("SELECT body FROM payjoin_sends WHERE id = ?1", [id], |r| r.get::<_, String>(0))
            .optional()
            .map_err(io)?
            .map(decode)
            .transpose()
    }

    fn list(&self) -> Result<Vec<PayjoinSendRecord>, JournalError> {
        let conn = self.conn.lock().map_err(io)?;
        let mut stmt = conn.prepare("SELECT body FROM payjoin_sends ORDER BY seq").map_err(io)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(io)?;
        rows.map(|r| r.map_err(io).and_then(decode)).collect()
    }
}
