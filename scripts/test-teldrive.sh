#!/usr/bin/env bash
# A throwaway teldrive for Kosha's tests, all on this computer.
#
# It runs the pinned teldrive release with its built-in "filesystem" Telegram stand-in, so no
# Telegram account is touched, plus a PostgreSQL container (podman or docker). It makes one
# user and one API key straight in the database, because Telegram login is not available
# with the stand-in.
#
#   scripts/test-teldrive.sh up     start it; prints the two lines the tests read
#   scripts/test-teldrive.sh down   stop it and delete its files
#
# Everything lives in .test-env/ (ignored by git).
set -euo pipefail

VERSION=2.0.14
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENV_DIR="$ROOT/.test-env"
PG_NAME=kosha-test-postgres
PG_PORT="${KOSHA_TEST_PG_PORT:-55432}"
TD_PORT="${KOSHA_TEST_TD_PORT:-58080}"

runtime() {
  if command -v podman >/dev/null && podman ps >/dev/null 2>&1; then echo podman
  elif command -v docker >/dev/null && docker ps >/dev/null 2>&1; then echo docker
  else echo "Needs podman or docker." >&2; exit 1; fi
}

fetch_teldrive() {
  local dir="$ENV_DIR/teldrive-$VERSION"
  [ -x "$dir/teldrive" ] && return
  mkdir -p "$dir"
  local arch; arch=$(uname -m); case "$arch" in x86_64) arch=amd64;; aarch64) arch=arm64;; esac
  local tarball="teldrive-$VERSION-linux-$arch.tar.gz"
  local base="https://github.com/tgdrive/teldrive/releases/download/$VERSION"
  curl -fsSL -o "$dir/$tarball" "$base/$tarball"
  curl -fsSL -o "$dir/checksums.txt" "$base/teldrive_checksums.txt"
  (cd "$dir" && grep " $tarball\$" checksums.txt | sha256sum -c --quiet)
  tar -xzf "$dir/$tarball" -C "$dir" teldrive
}

up() {
  local rt; rt=$(runtime)
  mkdir -p "$ENV_DIR"
  fetch_teldrive
  if ! $rt container exists "$PG_NAME" 2>/dev/null && ! $rt inspect "$PG_NAME" >/dev/null 2>&1; then
    $rt run -d --name "$PG_NAME" -p "127.0.0.1:$PG_PORT:5432" \
      -e POSTGRES_PASSWORD=kosha-test -e POSTGRES_DB=teldrive docker.io/library/postgres:17-alpine >/dev/null
  else
    $rt start "$PG_NAME" >/dev/null
  fi
  for _ in $(seq 60); do $rt exec "$PG_NAME" pg_isready -U postgres -d teldrive >/dev/null 2>&1 && break; sleep 1; done

  local secrets="$ENV_DIR/secrets"
  [ -f "$secrets" ] || printf 'SIGNING=%s\nDATA=%s\nAPI_KEY=tdk_%s\n' \
    "$(openssl rand -base64 32)" "$(openssl rand -base64 32)" "$(openssl rand -base64 32 | tr '+/' '-_' | tr -d '=')" > "$secrets"
  # shellcheck disable=SC1090
  . "$secrets"

  cat > "$ENV_DIR/config.toml" <<EOF
[http]
address = "127.0.0.1:$TD_PORT"

[database]
url = "postgres://postgres:kosha-test@127.0.0.1:$PG_PORT/teldrive?sslmode=disable"

[telegram]
backend = "filesystem"
local-root = "$ENV_DIR/local-telegram"

[security]
signing-key = "$SIGNING"
data-key = "$DATA"

[logging]
log-level = "warn"
EOF
  local td="$ENV_DIR/teldrive-$VERSION/teldrive"
  "$td" migrate up --config "$ENV_DIR/config.toml" > "$ENV_DIR/migrate.log" 2>&1 || { cat "$ENV_DIR/migrate.log" >&2; exit 1; }
  local hash; hash=$(printf '%s' "$API_KEY" | sha256sum | cut -d' ' -f1)
  $rt exec -i "$PG_NAME" psql -q -U postgres -d teldrive -v ON_ERROR_STOP=1 >/dev/null <<EOF
INSERT INTO teldrive.users (user_id, display_name, username) VALUES (1001, 'Kosha Test', 'kosha_test') ON CONFLICT DO NOTHING;
INSERT INTO teldrive.api_keys (user_id, name, key_prefix, secret_hash)
  VALUES (1001, 'kosha-test', substr('$API_KEY', 1, 16), decode('$hash', 'hex')) ON CONFLICT DO NOTHING;
EOF
  if ! curl -fsS -o /dev/null "http://127.0.0.1:$TD_PORT/v1/files" -H "X-Api-Key: $API_KEY" 2>/dev/null; then
    nohup "$td" run --config "$ENV_DIR/config.toml" > "$ENV_DIR/teldrive.log" 2>&1 &
    echo $! > "$ENV_DIR/teldrive.pid"
    for _ in $(seq 40); do curl -fsS -o /dev/null "http://127.0.0.1:$TD_PORT/v1/files" -H "X-Api-Key: $API_KEY" 2>/dev/null && break; sleep 0.5; done
  fi
  if ! curl -fsS -o /dev/null "http://127.0.0.1:$TD_PORT/v1/files" -H "X-Api-Key: $API_KEY"; then
    echo "teldrive did not start; its log:" >&2; tail -20 "$ENV_DIR/teldrive.log" >&2; exit 1
  fi
  echo "KOSHA_TEST_TELDRIVE_URL=http://127.0.0.1:$TD_PORT"
  echo "KOSHA_TEST_TELDRIVE_KEY=$API_KEY"
  echo "KOSHA_TEST_TELEGRAM_ROOT=$ENV_DIR/local-telegram"
}

down() {
  local rt; rt=$(runtime)
  [ -f "$ENV_DIR/teldrive.pid" ] && kill "$(cat "$ENV_DIR/teldrive.pid")" 2>/dev/null || true
  $rt rm -f "$PG_NAME" >/dev/null 2>&1 || true
  rm -rf "$ENV_DIR"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) echo "usage: $0 up|down" >&2; exit 2 ;;
esac
