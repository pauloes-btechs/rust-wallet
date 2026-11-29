#!/usr/bin/env bash
# payjoin-mailroom for the regtest harness: one instance as the BIP 77
# payjoin directory, a second as the OHTTP relay in front of it (a single
# mailroom refuses to relay to itself). Loopback only, plain HTTP. Ports are
# Sovereign Wallet's +100, so both harnesses can run together.
#
#   payjoin-mailroom.sh install   build the pinned release from crates.io
#   payjoin-mailroom.sh start     directory http://127.0.0.1:18190, relay http://127.0.0.1:18191
#   payjoin-mailroom.sh stop
#
# 0.1.3 is built on payjoin ^1.2, compatible with the payjoin 1.3 sender the
# wallet uses. `--locked` builds against the crate's own Cargo.lock, whose
# crate checksums cargo verifies.
set -euo pipefail
VERSION=0.1.3
HERE="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="${RW_MAILROOM_ROOT:-$HERE/data/payjoin-mailroom}"
BIN="$ROOT/bin/payjoin-mailroom"
DIRECTORY_LISTEN=127.0.0.1:18190
RELAY_LISTEN=127.0.0.1:18191

wait_healthy() {
  for _ in $(seq 1 60); do
    curl -fsS --noproxy '*' "http://$1/health" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  echo "payjoin-mailroom on $1 did not become healthy; log:" >&2
  cat "$ROOT/$2.log" >&2 || true
  exit 1
}

case "${1:-}" in
  install)
    if [ -x "$BIN" ] && "$BIN" --version 2>/dev/null | grep -q "$VERSION"; then
      echo "payjoin-mailroom $VERSION already installed"
    else
      cargo install payjoin-mailroom --version "$VERSION" --locked --root "$ROOT"
    fi
    ;;
  start)
    [ -x "$BIN" ] || { echo "run '$0 install' first" >&2; exit 1; }
    "$0" stop >/dev/null 2>&1 || true
    for role in directory relay; do
      listen=$DIRECTORY_LISTEN
      [ "$role" = relay ] && listen=$RELAY_LISTEN
      mkdir -p "$ROOT/$role"
      printf 'listener = "%s"\nstorage_dir = "%s"\ntimeout = 30\n' "$listen" "$ROOT/$role/data" >"$ROOT/$role/config.toml"
      nohup "$BIN" --config "$ROOT/$role/config.toml" >"$ROOT/$role.log" 2>&1 &
      echo $! >"$ROOT/$role.pid"
    done
    wait_healthy "$DIRECTORY_LISTEN" directory
    wait_healthy "$RELAY_LISTEN" relay
    echo "payjoin directory http://$DIRECTORY_LISTEN, OHTTP relay http://$RELAY_LISTEN"
    ;;
  stop)
    for role in relay directory; do
      if [ -f "$ROOT/$role.pid" ]; then
        kill "$(cat "$ROOT/$role.pid")" 2>/dev/null || true
        rm -f "$ROOT/$role.pid"
      fi
    done
    ;;
  *)
    echo "usage: $0 install|start|stop" >&2
    exit 2
    ;;
esac
