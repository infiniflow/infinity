#!/usr/bin/env bash
# Open cost against the number of tables: the shape a server wakes up in.
#
# `recover_mem_index` walks every index the catalog lists and, for each one,
# computes the gap from the records and the block metadata. That walk is serial,
# so a directory with a thousand small tables pays it a thousand times - and the
# reference's own startup does the same walk. This script measures it instead of
# arguing about it: build N tables with one secondary index each, stop the
# server with `kill -9`, and time the restart to the `serving on` line.
#
#   rust_engine/scripts/soak_open_scale.sh --tables=50
#   rust_engine/scripts/soak_open_scale.sh --tables=500 --rows=2
#
# Flags (defaults come from the environment of the same name):
#   --tables=N    tables to create                  (OPEN_SCALE_TABLES, 100)
#   --rows=N      rows per table                    (OPEN_SCALE_ROWS, 2)
#   --dir=PATH    work directory                    (OPEN_SCALE_DIR, .scratch/open-scale)
#   --port=N      Thrift port                       (OPEN_SCALE_PORT, 23957)
#   --http-port=N HTTP port                         (OPEN_SCALE_HTTP_PORT, 23960)
#   --restarts=N  timed restarts after the build    (OPEN_SCALE_RESTARTS, 1)
#   --limit-ms=N  fail when the last restart is over N ms  (OPEN_SCALE_LIMIT_MS, 0)
#   --bin=PATH    server binary                     (INFINITY_SERVER_BIN, target/release/infinity)
#
# The last line is machine-readable:
#
#   open-scale tables=500 rows=2 startup_ms=1432
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"

bin="${INFINITY_SERVER_BIN:-$root/rust_engine/target/release/infinity}"
tables="${OPEN_SCALE_TABLES:-100}"
rows="${OPEN_SCALE_ROWS:-2}"
dir="${OPEN_SCALE_DIR:-$root/.scratch/open-scale}"
port="${OPEN_SCALE_PORT:-23957}"
http="${OPEN_SCALE_HTTP_PORT:-23960}"
restarts="${OPEN_SCALE_RESTARTS:-1}"
limit_ms="${OPEN_SCALE_LIMIT_MS:-0}"

while [ $# -gt 0 ]; do
  case "$1" in
    --tables=*) tables="${1#*=}" ;;
    --rows=*) rows="${1#*=}" ;;
    --dir=*) dir="${1#*=}" ;;
    --port=*) port="${1#*=}" ;;
    --http-port=*) http="${1#*=}" ;;
    --restarts=*) restarts="${1#*=}" ;;
    --limit-ms=*) limit_ms="${1#*=}" ;;
    --bin=*) bin="${1#*=}" ;;
    -h|--help) sed -n '2,34p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

export INFINITY_HTTP_BIND="127.0.0.1:${http}"

srv=""
last_ms=""
say() { echo "== $*"; }
bad() {
  echo "FAIL: $*" >&2
  exit 1
}
cleanup() { kill -9 "$srv" 2>/dev/null; }
trap cleanup EXIT

q() {
  local payload
  payload=$(python3 -c 'import json,sys; print(json.dumps({"sql": sys.argv[1]}))' "$1")
  curl -sS -m 3600 -X POST "http://127.0.0.1:${http}/query" --data-binary "$payload" |
    python3 -c '
import json, sys
raw = sys.stdin.read()
try:
    doc = json.loads(raw)
except Exception:
    print("ERR:unparseable reply: " + raw[:200]); raise SystemExit(0)
if "error" in doc:
    print("ERR:" + str(doc["error"]))
else:
    cells = doc.get("rows") or []
    print("" if not cells or not cells[0] else str(cells[0][0]))
'
}

run() {
  local out
  out=$(q "$1")
  case "$out" in ERR:*) bad "statement failed: $1 -> ${out#ERR:}" ;; esac
}

start() {
  local tag="$1"
  local log="$dir/server-$tag.log"
  local begin deadline
  begin=$(python3 -c 'import time; print(int(time.time()*1000))')
  "$bin" serve "$dir/db" "127.0.0.1:$port" >"$log" 2>&1 &
  srv=$!
  deadline=$(( $(date +%s) + 600 ))
  while ! grep -q "serving on" "$log" 2>/dev/null; do
    if ! kill -0 "$srv" 2>/dev/null; then
      bad "$tag: the server exited before it was ready: $(tail -n 3 "$log" | tr '\n' ' ')"
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      bad "$tag: the readiness line never appeared: $log"
    fi
    sleep 0.1
  done
  last_ms=$(( $(python3 -c 'import time; print(int(time.time()*1000))') - begin ))
  echo "   $tag: startup ${last_ms} ms"
}

stop() {
  kill -9 "$srv" 2>/dev/null
  wait "$srv" 2>/dev/null
  # The catalog's `LOCK` can outlive the process for a moment (RocksDB releases
  # it on close, and a `kill -9` skips the close); a restart that lands inside
  # that window fails on the lock instead of measuring the open.
  sleep 1
  srv=""
}

mkdir -p "$dir"
rm -rf "$dir/db" "$dir"/*.log

say "open-scale: tables=$tables rows=$rows restarts=$restarts work=$dir"
say "binary: $bin"

start "build"
i=1
while [ "$i" -le "$tables" ]; do
  run "CREATE TABLE t${i} (id INTEGER, v INTEGER);"
  values=""
  j=1
  while [ "$j" -le "$rows" ]; do
    if [ -z "$values" ]; then
      values="(${j},${j})"
    else
      values="${values},(${j},${j})"
    fi
    j=$((j + 1))
  done
  run "INSERT INTO t${i} VALUES ${values};"
  run "CREATE INDEX t${i}_i ON t${i} (id);"
  if [ $((i % 100)) -eq 0 ]; then
    echo "   created $i tables"
  fi
  i=$((i + 1))
done
run "FLUSH DATA;"
stop

# A stop with no shutdown dump is the state a crash leaves; the restart pays the
# full walk. The second restart sees the same directory, so the pair separates
# "cost of the data" from "cost of the first pass".
r=1
while [ "$r" -le "$restarts" ]; do
  start "restart-$r"
  r=$((r + 1))
done
stop

echo "open-scale tables=$tables rows=$rows startup_ms=$last_ms"

# A budget makes this a gate instead of a report: the number a supervisor sees
# either fits the deployment's restart target or the run fails here.
if [ "$limit_ms" -gt 0 ] && [ "$last_ms" -gt "$limit_ms" ]; then
  bad "startup ${last_ms} ms is over the ${limit_ms} ms budget (${tables} tables)"
fi
