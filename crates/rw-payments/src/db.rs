//! The on-disk journal (`intents.db`) is a SQLCipher database keyed with a
//! random 32-byte key. Both the intent store and the payjoin journal open it
//! through [`open_encrypted`]; the key comes from the OS keychain
//! ([`keychain_key`], `keychain` feature) or, headless, from the caller.

use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

/// Raw SQLCipher key (no passphrase KDF: it is already uniformly random).
pub type DbKey = [u8; 32];

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Opens (or creates) the encrypted database at `path`. A plaintext database
/// left by an earlier version is encrypted in place first, keeping every row.
/// A wrong key fails here (`file is not a database`); nothing is overwritten.
pub fn open_encrypted(path: &Path, key: &DbKey) -> rusqlite::Result<Connection> {
    if is_plaintext(path) {
        encrypt_in_place(path, key)?;
    }
    let conn = Connection::open(path)?;
    apply_key(&conn, key)?;
    // SQLCipher only checks the key on first read.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
    Ok(conn)
}

fn key_literal(key: &DbKey) -> String {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"x'{hex}'\"")
}

fn apply_key(conn: &Connection, key: &DbKey) -> rusqlite::Result<()> {
    conn.execute_batch(&format!("PRAGMA key = {};", key_literal(key)))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// A plaintext SQLite file starts with the fixed header; a SQLCipher file is
/// random from byte 0. A WAL database whose main file was never checkpointed
/// can be empty with all its data in `-wal`.
fn is_plaintext(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    bytes.starts_with(SQLITE_HEADER) || (bytes.is_empty() && sidecar(path, "-wal").exists())
}

fn encrypt_in_place(path: &Path, key: &DbKey) -> rusqlite::Result<()> {
    let tmp = sidecar(path, ".encrypting");
    let _ = std::fs::remove_file(&tmp);
    let tables = {
        let plain = Connection::open(path)?;
        // Fold the WAL into the main file so the export sees every committed row.
        plain.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let tables = row_counts(&plain)?;
        let tmp_sql = tmp.to_string_lossy().replace('\'', "''");
        plain.execute_batch(&format!(
            "ATTACH DATABASE '{tmp_sql}' AS enc KEY {};
             SELECT sqlcipher_export('enc');
             DETACH DATABASE enc;",
            key_literal(key)
        ))?;
        tables
    };
    // Verify the copy before the plaintext is replaced.
    {
        let enc = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        apply_key(&enc, key)?;
        if row_counts(&enc)? != tables {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail("encrypted copy does not match the plaintext journal"));
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| fail(format!("replacing the journal: {e}")))?;
    for s in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(sidecar(path, s));
    }
    Ok(())
}

fn fail(msg: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR), Some(msg.into()))
}

fn row_counts(conn: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    names
        .into_iter()
        .map(|n| {
            let c =
                conn.query_row(&format!("SELECT count(*) FROM \"{}\"", n.replace('"', "\"\"")), [], |r| r.get(0))?;
            Ok((n, c))
        })
        .collect()
}

/// The journal key for `account`, created on first use and kept in the OS
/// keychain (macOS Keychain, Windows Credential Manager, Secret Service).
#[cfg(feature = "keychain")]
pub fn keychain_key(service: &str, account: &str) -> Result<DbKey, String> {
    let entry = keyring::Entry::new(service, account).map_err(|e| format!("keychain: {e}"))?;
    match entry.get_secret() {
        Ok(v) => v.try_into().map_err(|_| "keychain: the journal key entry is not 32 bytes".to_string()),
        Err(keyring::Error::NoEntry) => {
            let mut k: DbKey = [0; 32];
            getrandom::fill(&mut k).map_err(|e| format!("random key: {e}"))?;
            entry.set_secret(&k).map_err(|e| format!("keychain: storing the journal key: {e}"))?;
            // Never encrypt anything under a key the keychain did not keep.
            match entry.get_secret() {
                Ok(back) if back == k => Ok(k),
                _ => Err("keychain: the journal key did not persist".into()),
            }
        }
        Err(e) => Err(format!("keychain: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: DbKey = [7; 32];

    #[test]
    fn new_file_is_encrypted_and_reopens_with_its_key_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.db");
        {
            let c = open_encrypted(&p, &K).unwrap();
            c.execute_batch("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('secret-destination');").unwrap();
        }
        let raw = std::fs::read(&p).unwrap();
        assert!(!raw.starts_with(SQLITE_HEADER));
        assert!(!raw.windows(18).any(|w| w == b"secret-destination"));
        let c = open_encrypted(&p, &K).unwrap();
        let x: String = c.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, "secret-destination");
        assert!(open_encrypted(&p, &[8; 32]).is_err());
    }

    #[test]
    fn plaintext_journal_is_migrated_with_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.db");
        {
            // An earlier version's file: plaintext, WAL, rows still in the -wal.
            let c = Connection::open(&p).unwrap();
            c.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE t (x TEXT);
                 INSERT INTO t VALUES ('a'); INSERT INTO t VALUES ('b');",
            )
            .unwrap();
            std::mem::forget(c); // as if the process died before a checkpoint
        }
        assert!(is_plaintext(&p));
        let c = open_encrypted(&p, &K).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        drop(c);
        assert!(!is_plaintext(&p));
        assert!(!sidecar(&p, ".encrypting").exists());
    }
}
