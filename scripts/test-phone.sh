#!/usr/bin/env bash
# Test servers for trying the phone app by hand, all on this computer: the test teldrive
# (scripts/test-teldrive.sh), a fresh Brahma server, and a test account holding a folder of
# sample files. The phone or emulator reaches them over USB through `adb reverse`, so nothing
# goes over the network and no real account is touched.
#
#   scripts/test-phone.sh up       start everything; prints what to type into the app
#   scripts/test-phone.sh laptop   one sync by the "test laptop" (its folder: .test-env/phone/files)
#   scripts/test-phone.sh laptop --delete   the same, carrying out a large deletion it would hold
#   scripts/test-phone.sh down     stop the Brahma server and delete its files
#
# Needs Node 24+ and brahma's server (../../brahma/server, or set BRAHMA_SERVER_TS).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENV_DIR="$ROOT/.test-env"
DIR="$ENV_DIR/phone"
PORT="${KOSHA_TEST_BRAHMA_PORT:-58787}"
SERVER_TS="${BRAHMA_SERVER_TS:-$ROOT/../../brahma/server/src/home.ts}"

up() {
  eval "$("$ROOT/scripts/test-teldrive.sh" up | grep '^KOSHA_TEST_TELDRIVE')"
  if [ -f "$DIR/server.pid" ] && kill -0 "$(cat "$DIR/server.pid")" 2>/dev/null; then
    echo "Already up." >&2
  else
    rm -rf "$DIR" && mkdir -p "$DIR/brahma"
    BRAHMA_SERVER_HOME="$DIR/brahma" node "$SERVER_TS" init "$PORT" >/dev/null
    sed -i -e 's/^HOST=.*/HOST=127.0.0.1/' -e "s/^PORT=.*/PORT=$PORT/" "$DIR/brahma/server.env"
    BRAHMA_SERVER_HOME="$DIR/brahma" setsid node "$SERVER_TS" serve >"$DIR/server.log" 2>&1 &
    echo $! >"$DIR/server.pid"
    for _ in $(seq 40); do grep -q listening "$DIR/server.log" && break; sleep 0.5; done
    grep -q listening "$DIR/server.log" || { cat "$DIR/server.log" >&2; exit 1; }

    local files="$DIR/files"
    mkdir -p "$files/notes" "$files/photos/2026"
    printf 'Shopping: rice, lentils, coconut oil\n' >"$files/notes/shopping.txt"
    printf '# Plans\n\nTry Kosha on the phone.\n' >"$files/notes/plans.md"
    head -c 300000 /dev/urandom >"$files/photos/2026/beach.jpg"
    head -c 2000000 /dev/urandom >"$files/photos/2026/hills.jpg"
    printf 'top-level file\n' >"$files/readme.txt"
    local setup; setup=$(grep '^SETUP_CODE=' "$DIR/brahma/server.env" | cut -d= -f2-)
    (cd "$ROOT" && cargo run -q -p kosha-core --example test_account -- setup \
      "http://127.0.0.1:$PORT" "$setup" "$KOSHA_TEST_TELDRIVE_URL" "$KOSHA_TEST_TELDRIVE_KEY" \
      Shared "$files")
  fi
  local td_port="${KOSHA_TEST_TELDRIVE_URL##*:}"
  if command -v adb >/dev/null && adb get-state >/dev/null 2>&1; then
    adb reverse "tcp:$PORT" "tcp:$PORT" >/dev/null
    adb reverse "tcp:$td_port" "tcp:$td_port" >/dev/null
    echo "adb reverse set for ports $PORT and $td_port."
  else
    echo "No phone on adb: plug it in and run this again to forward the ports."
  fi
  echo "In the app: server http://127.0.0.1:$PORT, e-mail person@example.com,"
  echo "password: correct horse battery staple"
}

laptop() {
  [ -d "$DIR/files" ] || { echo "Not up: run $0 up first." >&2; exit 1; }
  (cd "$ROOT" && cargo run -q -p kosha-core --example test_account -- sync ${1:+"$1"} "$DIR/files")
}

down() {
  if [ -f "$DIR/server.pid" ]; then kill "$(cat "$DIR/server.pid")" 2>/dev/null || true; fi
  rm -rf "$DIR"
  echo "Stopped. (The test teldrive stays up: scripts/test-teldrive.sh down.)"
}

case "${1:-}" in
  up) up ;;
  laptop) laptop "${2:-}" ;;
  down) down ;;
  *) echo "usage: $0 up|laptop [--delete]|down" >&2; exit 2 ;;
esac
