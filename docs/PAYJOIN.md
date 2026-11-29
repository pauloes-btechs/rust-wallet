# Payjoin (BIP 77)

rust-wallet can pay a `bitcoin:` URI that carries a BIP 77 `pj=` endpoint as
a **payjoin**: the receiver adds one of its own coins to the transaction.
On-chain, an observer can no longer assume every input belongs to the payer
or tell which output is change, which breaks the common-input-ownership
heuristic chain analysis is built on. It helps everyone's privacy, not only
the two parties'.

Built on [rust-payjoin](https://github.com/payjoin/rust-payjoin) `payjoin`
1.3 (`v2` feature only) and LND's `walletrpc.WalletKit`. Same design as
Sovereign Wallet's payjoin sends (TypeScript, rust-payjoin's WASM build);
here the native crate.

## What exists

- **Sends only**, in the CLI (`rw payjoin`) and the desktop app (Send
  detects `pj=`; the relay is set on the Node page). Receiving is a
  follow-up.
- **BIP 77 only.** A BIP 78 (v1) endpoint is not payable by the v2 sender; such
  a URI is sent as an ordinary payment.
- The web demo replays a recording, so it shows that a request supports
  payjoin and explains that payjoin needs a live node.

## Flow

```
rw-payjoin (crates/rw-payjoin)                        LND (WalletKit)         relay → directory → receiver
  start ─ FundPsbt (inputs leased deadline + 24h) ─────▶
        ─ FinalizePsbt → signed original = FALLBACK ───▶
        ─ journal: awaiting-receiver (fallback saved) 
  negotiate ─ POST original (OHTTP, HPKE) ───────────────────────────────────────▶
            ─ poll ◀─────────────────────────────────────────────── proposal (+ receiver input)
            ─ rust-payjoin checks it (no output substitution, fees, our inputs intact)
            ─ restore our inputs' sighash/derivations; FinalizePsbt ─▶
            ─ journal: publishing payjoin
  publish   ─ PublishTransaction (label rw-payjoin:<id>) ─▶   → sent (payjoin)
  any failure, no answer by the deadline, no receiver input, or a refused payjoin:
            ─ journal: publishing fallback → PublishTransaction → sent (fallback)
```

**The payment always goes out**: as a payjoin when the receiver cooperates,
as the ordinary signed original otherwise. Both spend the same inputs, so at
most one confirms.

## Safety rules

| Rule | Why |
| --- | --- |
| Every phase is journaled before it is acted on (SQLCipher-encrypted SQLite, WAL, `synchronous=FULL`, same file as the intent journal) | A restart resumes; it only re-publishes a transaction it already recorded |
| rust-payjoin's session events are journaled too, and replayed on resume | Polling continues in the *same* session; nothing is re-offered under a new key |
| Output substitution always disabled | The receiver cannot redirect or reduce the payment |
| A proposal without a receiver input → fallback | No claimed privacy gain that didn't happen |
| Inputs leased for timeout + 24 h, never released once offered | The receiver holds a fully signed original it may broadcast |
| Refused fallback → `needs-recovery`, coins stay leased | A human decides; the original might still confirm |
| Client `requestId` | A retried click returns the same send, never funds a second |
| Refuses while an earlier on-chain send is unresolved | Same rule as ordinary sends |
| Changing or clearing the relay → running sends fall back | No contact with a relay the user no longer wants |
| Sends are scoped to the node (identity pubkey) that funded them | A shared journal never resumes another node's sends |

### Gotcha carried over from Sovereign (measured on regtest)

A proposal carries our inputs stripped of signing metadata. rust-payjoin
restores the UTXOs and derivations it saw in the original, but we offer the
*signed* original (finalization drops derivations) and nothing restores the
sighash type: LND's FinalizePsbt then signs with sighash `0x00`, invalid for
segwit v0, and the broadcast is refused. `restore_sender_inputs` copies those
fields back from our funded PSBT before LND signs.

## Privacy

- The wallet talks only to the **OHTTP relay you configure**. The relay sees
  your IP but not the content; the directory sees the content (encrypted
  end-to-end to the receiver) but not your IP.
- **There is no default relay.** Runtime code hard-codes no remote host; with
  no relay set, payjoin is off and nothing leaves the machine for it.
- https only (plain http only on localhost, for the regtest harness); an
  origin only; no redirects followed.

## Using it

```sh
rw --payjoin-relay https://<relay> payjoin 'bitcoin:bcrt1…?amount=0.0006&pj=…'   # waits, prints the route
rw --payjoin-relay https://<relay> payjoins                                       # history
```

Desktop: Node → *Payjoin (private payments)* → set the relay. Then paste the
URI in Send; "Pay by payjoin" is on by default when the receiver supports it.

## Tests

| Test | Proves |
| --- | --- |
| `rw-payjoin/tests/sends.rs` (16) | Every route against a fake node + fake receiver: payjoin, deadline/no-input/error fallbacks, refusal → fallback, refused fallback → needs-recovery (no lease release), unreachable node retried with the same tx, `requestId` idempotency, failed start releases leases and journals nothing, resume-not-reopen after restart, publishing resumes the recorded tx, expired-on-restart, other node's sends untouched, relay change |
| `rw-payjoin/tests/bip77.rs` (2) | Real rust-payjoin **receiver** + real **payjoin-mailroom** + real keys: a 2-input payjoin with every input signed; a silent receiver → the original really posted, fallback at the deadline |
| `rw-litd/tests/payjoin.rs` (2, regtest) | Alice's real LND pays a receiver whose coin is a real UTXO; the payjoin **confirms on chain** with the receiver's coin as an input; a silent receiver's fallback confirms |

## Follow-ups

- Receiving payjoins (LND can't sign as a payjoin receiver with
  FinalizePsbt; needs SignPsbt with derivation info, as Sovereign's test receiver does).
- Watch a sent payjoin and rebroadcast the fallback if it's dropped.
- Retry/cancel actions for `needs-recovery` in the UI.
- Whether to ship a disclosed default relay (product call).
