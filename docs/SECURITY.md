# Security

## Trust boundaries

| Boundary | Control |
| --- | --- |
| Rust ↔ node | TLS pinned to the exact `tls.cert` DER (`rw-litd/src/tls.rs`); handshake signatures still verified. LND's cert is CA-flagged, which webpki rejects as an end entity, so pinning is stricter than disabling checks, not looser. Tested with an rcgen CA-flagged cert. |
| Auth | Macaroon read from disk per connection, sent as gRPC metadata. Never crosses into the webview, never logged. |
| Webview ↔ Rust | Tauri IPC; capability `core:default` only (no shell, fs, http plugins). App commands validate input in Rust. |
| Webview content | CSP: `script-src 'self' 'wasm-unsafe-eval'`, `connect-src ipc:` only; `freezePrototype`. |
| Sidecar | Every listener 127.0.0.1; UI password random per install, file mode 0600; mainnet sidecar refused. |
| Supply chain | litd fetched only if SHA-256 matches `sidecars.lock.json` (copied from the signed release manifest); protos vendored byte-for-byte with provenance in `proto/upstream.json`; `Cargo.lock` committed. |
| Payjoin egress | Only to the user-configured OHTTP relay (https, origin only, no redirects); no default relay; output substitution disabled; see [PAYJOIN.md](PAYJOIN.md). |
| Web demo | Static, no backend, no env vars. CSP `default-src 'none'`, `script-src 'self' 'wasm-unsafe-eval'`, `style-src 'self'`, `connect-src 'self'`, `frame-ancestors 'none'`; no inline scripts (Trunk's loader is externalized at build). |

## Input gates

- `rw_core::parse_destination` checksum-verifies BOLT-11 (bech32 without the
  90-char limit) and segwit/taproot addresses and rejects a destination for
  the wrong network *before* an intent is authorized.
- The mainnet guard checks the node-reported network on connect and before
  every write.

## Secrets inventory

| Secret | Where | Notes |
| --- | --- | --- |
| admin.macaroon | node data dir | path only in `connection.json` |
| litd UI password | app data dir, 0600 | random, never shown |
| Wallet password | typed by the user | passed to UnlockWallet, not stored |
| Aezeed | shown once at creation | never stored by the app |
| Journal key (32 random bytes) | OS keychain: service `rust-wallet`, account `journal:<db path>` | encrypts `intents.db` (SQLCipher); headless machines pass `RW_DB_KEY` (64 hex) to the CLI instead |
| Regtest creds | `harness/regtest/creds/` | throwaway, gitignored |

## Data at rest

`intents.db` (payment intents, destinations, payjoin sessions and their signed
fallback transactions) is a SQLCipher database. The key is created on first
use, read back from the keychain before anything is encrypted with it, and
never written to disk by the app. A plaintext journal from an earlier version
is encrypted in place on first open: every table's row count is checked
against the plaintext before the file is replaced. Lose the keychain entry and
the journal can't be opened; the app refuses rather than overwriting it (the
node still has the funds and payment history; only the local journal is lost).
The replaced plaintext file is unlinked, not securely wiped.

Nothing in this repo needs a `.env`. Never put a secret in a Vercel env var:
the demo is a static WASM bundle anyone can read.

## Reporting

Open a private security advisory on the GitHub repository.
