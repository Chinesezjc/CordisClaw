#!/usr/bin/env bash
# Keep cordisclaw answering even when its own process is gone.
#
# The runtime can only report that it is unhealthy while it is alive; on
# 2026-12-15 target/ was wiped and the service spent three days in a
# 203/EXEC restart loop, 47k attempts, with nobody to say so. This runs from a
# timer instead: if port 8099 is not accepting, it rebuilds (when the binary is
# gone), restarts the unit, and writes down which of the two it found.
#
# Rate limited on purpose: a service that cannot stay up should stop being
# restarted and leave a line saying so, rather than spin all night.

set -u

SERVICE="cordisclaw"
PORT="${CORDIS_WATCHDOG_PORT:-8099}"
HOST="${CORDIS_WATCHDOG_HOST:-127.0.0.1}"
REPO="${CORDIS_WATCHDOG_REPO:-/root/CordisClaw}"
BIN="$REPO/target/debug/cordis-runtime"
STATE_DIR="${CORDIS_WATCHDOG_STATE:-/run/cordisclaw-watchdog}"
MAX_RESTARTS="${CORDIS_WATCHDOG_MAX_RESTARTS:-6}"
WINDOW_SECS="${CORDIS_WATCHDOG_WINDOW:-3600}"
REBUILD_TIMEOUT="${CORDIS_WATCHDOG_REBUILD_TIMEOUT:-600}"
LOCK=/run/lock/cordisclaw-watchdog.lock
TAG="cordisclaw-watchdog"

log() { logger -t "$TAG" -- "$*" 2>/dev/null || echo "$TAG: $*" >&2; }

mkdir -p "$STATE_DIR" "$(dirname "$LOCK")" 2>/dev/null || true
exec 9>"$LOCK" || exit 0
flock -n 9 || exit 0

# Port open means the runtime is serving; nothing to do.
if timeout 5 bash -c "exec 3<>/dev/tcp/$HOST/$PORT" 2>/dev/null; then
    exit 0
fi

if systemctl is-active --quiet "$SERVICE"; then
    reason="port $PORT closed while $SERVICE is active"
else
    reason="$SERVICE is $(systemctl is-active "$SERVICE" 2>/dev/null || echo unknown)"
fi

# Count restarts inside the window and refuse to keep spinning.
now=$(date +%s)
count=0
if [ -f "$STATE_DIR/restarts" ]; then
    while read -r stamp; do
        [ -n "$stamp" ] || continue
        if [ $((now - stamp)) -lt "$WINDOW_SECS" ]; then
            count=$((count + 1))
        fi
    done < "$STATE_DIR/restarts"
fi
if [ "$count" -ge "$MAX_RESTARTS" ]; then
    log "giving up: $count restarts in ${WINDOW_SECS}s, still $reason"
    exit 1
fi

if [ ! -x "$BIN" ]; then
    log "binary missing at $BIN ($reason); rebuilding"
    ( cd "$REPO" && timeout "$REBUILD_TIMEOUT" cargo build -p cordis-cli ) \
        >>"$STATE_DIR/rebuild.log" 2>&1
    if [ ! -x "$BIN" ]; then
        log "rebuild produced no binary; leaving $SERVICE stopped"
        exit 1
    fi
    log "rebuild finished, binary is back"
fi

echo "$now" >> "$STATE_DIR/restarts"
systemctl reset-failed "$SERVICE" 2>/dev/null || true
if systemctl restart "$SERVICE"; then
    log "restarted $SERVICE ($reason), restart $((count + 1))/${MAX_RESTARTS} in window"
else
    log "restart of $SERVICE failed ($reason)"
fi
