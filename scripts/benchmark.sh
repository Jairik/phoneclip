#!/usr/bin/env bash
# Repeatable resource benchmark for phoneclip.
#
# Measures the application only: uploads go over loopback with curl, so phone
# camera, mobile-browser and Wi-Fi time are excluded by design.
#
#   scripts/benchmark.sh                 # fake clipboard sink (does not touch your clipboard)
#   scripts/benchmark.sh --real-clipboard  # use wl-copy (replaces your clipboard!)
#   scripts/benchmark.sh --window        # also measure the QR window (opens it briefly)
#
# Requires: bash, curl, ss (iproute2). Optional: pidstat (sysstat) for a
# second CPU opinion. Builds the release binary and the genimg example.
set -euo pipefail

cd "$(dirname "$0")/.."
REAL_CLIPBOARD=0
WINDOW=0
for a in "$@"; do
  case "$a" in
    --real-clipboard) REAL_CLIPBOARD=1 ;;
    --window) WINDOW=1 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

BIN=${BIN:-target/release/phoneclip}
cargo build --release --quiet
cargo build --release --quiet --example genimg
GEN=target/release/examples/genimg

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
printf '#!/bin/sh\nexec cat >/dev/null\n' >"$WORK/sink"
chmod +x "$WORK/sink"
if [ "$REAL_CLIPBOARD" = 0 ]; then export PHONECLIP_CLIPBOARD_CMD="$WORK/sink"; fi
export XDG_CONFIG_HOME="$WORK/cfg" # ignore the user's config

now_ns() { date +%s%N; }
ms() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.2f", (b - a) / 1e6 }'; }
status_kb() { awk -v k="$2:" '$1 == k { print $2 }' "/proc/$1/status" 2>/dev/null || echo "?"; }
cpu_ticks() { awk '{ print $14 + $15 }' "/proc/$1/stat"; }
TCK=$(getconf CLK_TCK)

# start_session <args...>: launches phoneclip in terminal mode on loopback,
# sets PID, URL, START_NS, READY_NS.
start_session() {
  : >"$WORK/out"
  START_NS=$(now_ns)
  "$BIN" --terminal --no-notify --bind 127.0.0.1 "$@" >"$WORK/out" 2>"$WORK/err" &
  PID=$!
  URL=""
  for _ in $(seq 1 2000); do
    URL=$(grep -o 'http://[^ ]*' "$WORK/out" | head -1 || true)
    [ -n "$URL" ] && curl -s -o /dev/null --max-time 1 "$URL" && break
    sleep 0.001
  done
  READY_NS=$(now_ns)
}

stop_session() {
  kill "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
}

echo "# phoneclip benchmark  ($(date -Iseconds), $(uname -r), $(nproc) CPUs)"
echo
echo "## Binary"
echo "size: $(stat -c %s "$BIN") bytes ($(du -h "$BIN" | cut -f1))"
echo "linked: $(ldd "$BIN" | awk '{print $1}' | grep -v vdso | tr '\n' ' ')"
echo

echo "## Startup (terminal mode, 10 runs)"
total=0
for i in $(seq 1 10); do
  start_session --timeout 30s
  d=$(ms "$START_NS" "$READY_NS")
  total=$(awk -v t="$total" -v d="$d" 'BEGIN { print t + d }')
  stop_session
done
echo "exec -> first HTTP response served: avg $(awk -v t="$total" 'BEGIN { printf "%.2f", t / 10 }') ms (includes curl spawn per poll)"
echo

echo "## Idle while awaiting capture (terminal mode, 10 s)"
start_session --timeout 60s
sleep 0.5
t0=$(cpu_ticks "$PID")
sleep 10
t1=$(cpu_ticks "$PID")
echo "RSS: $(status_kb "$PID" VmRSS) kB   peak: $(status_kb "$PID" VmHWM) kB   threads: $(status_kb "$PID" Threads)"
echo "CPU: $((t1 - t0)) ticks in 10 s (1 tick = $((1000 / TCK)) ms) -> $(awk -v d=$((t1 - t0)) -v h="$TCK" 'BEGIN { printf "%.3f", d / h / 10 * 100 }') %"
if command -v pidstat >/dev/null; then pidstat -p "$PID" 1 3 | tail -1; fi
stop_session
echo

if [ "$WINDOW" = 1 ]; then
  echo "## QR window (opens on your desktop for ~6 s)"
  START_NS=$(now_ns)
  "$BIN" --no-notify --timeout 6s -v 2>"$WORK/werr" >/dev/null &
  PID=$!
  sleep 1
  t0=$(cpu_ticks "$PID")
  sleep 4
  t1=$(cpu_ticks "$PID")
  echo "RSS: $(status_kb "$PID" VmRSS) kB   peak: $(status_kb "$PID" VmHWM) kB"
  echo "CPU over 4 s (1 Hz countdown redraw): $((t1 - t0)) ticks"
  wait "$PID" 2>/dev/null || true
  grep -E 'first frame|session ready' "$WORK/werr" | sed 's/^phoneclip: /  /'
  echo
fi

echo "## Transfers (loopback; --multi so the process can be inspected afterwards)"
printf '%-8s %-12s %-10s %-10s %-12s %-12s\n' target file_bytes pixels upload_ms peak_rss_kB process_ms
for spec in 500000:500K 2000000:2M 5000000:5M 15000000:15M 25000000:25M; do
  bytes=${spec%%:*}; label=${spec##*:}
  info=$("$GEN" "$bytes" "$WORK/$label.jpg")
  dims=$(echo "$info" | awk '{ print $2 }')
  size=$(stat -c %s "$WORK/$label.jpg")
  start_session --multi --timeout 120s -v --max-upload-mb 30
  base=$(status_kb "$PID" VmHWM)
  t=$(curl -s -o /dev/null -w '%{time_total}' -H 'Content-Type: image/jpeg' \
        --data-binary @"$WORK/$label.jpg" "${URL}upload")
  peak=$(status_kb "$PID" VmHWM)
  proc=$(grep -o 'validated .* in [0-9.]*[mµ]*s' "$WORK/err" | awk '{ print $NF }' | tail -1)
  printf '%-8s %-12s %-10s %-10s %-12s %-12s\n' "$label" "$size" "$dims" \
    "$(awk -v t="$t" 'BEGIN { printf "%.1f", t * 1000 }')" "$base -> $peak" "$proc"
  stop_session
done
echo "(process_ms = validation + JPEG decode + EXIF orientation, from --verbose; PNG encoding streams into the clipboard pipe and is included in upload_ms)"
echo

echo "## Single-shot exit and cleanup"
start_session --timeout 30s
port=${URL#http://127.0.0.1:}; port=${port%%/*}
curl -s -o /dev/null -H 'Content-Type: image/jpeg' --data-binary @"$WORK/2M.jpg" "${URL}upload"
EXIT_START=$(now_ns)
code=0; wait "$PID" || code=$?
echo "exit code $code, process gone $(ms "$EXIT_START" "$(now_ns)") ms after response"
echo "phoneclip processes left: $(pgrep -c -x phoneclip || true)"
echo "listeners left on port $port: $(ss -Hltn "sport = :$port" | wc -l)"
if [ "$REAL_CLIPBOARD" = 1 ]; then
  echo "wl-copy clipboard provider (intentional):"
  ps -o pid,rss,etime,args -C wl-copy | sed 's/^/  /'
fi
