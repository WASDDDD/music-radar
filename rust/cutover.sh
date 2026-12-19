#!/usr/bin/env bash
# Cut-over for music-radar: stop `node server.mjs` and serve the same port with the pure Rust
# binary. Interactive: each step says what it does, waits for Enter and checks the result.
# Set MUSICRADAR_BIN to the binary to use (default: rust/app/target/release/server;
# `cargo build --release --manifest-path rust/app/Cargo.toml` builds it).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${MUSICRADAR_BIN:-$ROOT/rust/app/target/release/server}"
PORT="${PORT:-18772}"
HOST="${HOST:-0.0.0.0}"
CACHE="${MUSIC_CACHE:-/root/workspace/run/music-playback-research/verified-cache}"
LOG="$ROOT/rust-music-radar.log"
PIDFILE="$ROOT/rust-music-radar.pid"
HEALTH_URL="http://127.0.0.1:$PORT/api/health"

step() {
  echo
  echo "== $* =="
  read -r -p "Press Enter to continue (Ctrl-C to stop, nothing changed yet: $1)..." _ || exit 1
}

check_health() {
  curl -fsS -m 5 "$HEALTH_URL" >/dev/null 2>&1
}

stop_rust() {
  if [ -f "$PIDFILE" ]; then
    pid="$(cat "$PIDFILE" 2>/dev/null || true)"
    if [ -n "${pid:-}" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      sleep 1
    fi
    rm -f "$PIDFILE"
  fi
  pkill -f "$(basename "$BIN")" 2>/dev/null || true
}

start_rust() {
  setsid env PORT="$PORT" HOST="$HOST" MUSIC_CACHE="$CACHE" "$BIN" >>"$LOG" 2>&1 < /dev/null &
  echo $! >"$PIDFILE"
}

start_node() {
  (cd "$ROOT" && setsid env PORT="$PORT" HOST="$HOST" MUSIC_CACHE="$CACHE" node server.mjs >>"$LOG" 2>&1 < /dev/null &)
}

echo "music-radar cut-over"
echo "  binary : $BIN"
echo "  listen : $HOST:$PORT   cache: $CACHE"
echo "  original: node server.mjs (kept in place; rollback restarts it)"

if [ ! -x "$BIN" ]; then
  step "Build the release binary first: cargo build --release --manifest-path rust/app/Cargo.toml"
  (cd "$ROOT" && cargo build --release --manifest-path rust/app/Cargo.toml) || {
    echo "build failed; nothing changed"
    exit 1
  }
  [ -x "$BIN" ] || { echo "no binary at $BIN; nothing changed"; exit 1; }
fi

step "Check the current state"
echo "node server.mjs running: $(pgrep -fl "node server.mjs" || echo no)"
check_health && echo "health ($HEALTH_URL): OK" || echo "health: no answer right now"

step "Stop the original (node server.mjs)"
pkill -f "node server.mjs" 2>/dev/null || true
sleep 1
if pgrep -f "node server.mjs" >/dev/null 2>&1; then
  echo "node server.mjs is still running; stop it by hand and run this script again"
  exit 1
fi

step "Start the Rust binary on the same port"
start_rust
for _ in 1 2 3 4 5 6 7 8 9 10; do
  check_health && break
  sleep 1
done
if check_health; then
  echo "Rust binary answers: $(curl -fsS -m 5 "$HEALTH_URL")"
else
  echo "Rust binary did not answer on $HEALTH_URL; see $LOG"
  echo "Rolling back to the original..."
  stop_rust
  start_node
  sleep 2
  check_health && echo "original is back: OK" || echo "original did not answer either; check node/start scripts by hand"
  exit 1
fi

step "Smoke-check the static page and one live route"
curl -fsS -m 10 -o /dev/null -w "GET / -> %{http_code}, %{size_download} bytes\n" "http://127.0.0.1:$PORT/" || true
curl -fsS -m 30 -w "\nGET /.netlify/functions/search -> %{http_code}\n" \
  "http://127.0.0.1:$PORT/.netlify/functions/search?source=kuwo&keyword=%E6%9C%89%E4%BD%95%E4%B8%8D%E5%8F%AF&limit=3&page=0" | tail -c 400 || true
echo

echo
echo "Cut-over done. Rollback any time:"
echo "  kill \$(cat '$PIDFILE') 2>/dev/null; (cd '$ROOT' && PORT=$PORT MUSIC_CACHE='$CACHE' node server.mjs &)"
