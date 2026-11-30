#!/usr/bin/env bash
# Gate E — performance regression (plan §6 Gate E).
#
#   ./scripts/run_gate_e.sh [<golden_log>]
#
# With a golden log the script runs the *same* SDK driver that produced it
# (`go/cmd/sdk_benchmark` over the wire: insert / full select / point
# filter) against a freshly started Rust server, then applies
# `tools/ci_tools/check_benchmark_result.py` (<7% regression).
#
# Without a golden log it falls back to a within-machine self-baseline of the
# CLI benchmark driver (two runs of the same binary).
set -uo pipefail
caller_pwd="$PWD"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
status=0
# Scratch stays inside the checkout (.scratch/) so a run can be reproduced
# from the tree; nothing is written to /tmp.
scratch="$root/.scratch"
mkdir -p "$scratch"
latest="$scratch/infinity-bench.log"

echo "== Gate E =="
checker="$root/tools/ci_tools/check_benchmark_result.py"
if [[ ! -f "$checker" ]]; then
  echo "SKIP: $checker not present"
  exit 0
fi

cd "$here/.." || exit 1

if [[ $# -ge 1 ]]; then
  # Official comparison: the golden was produced by the SDK driver against the
  # C++ engine, so the candidate must use the same driver and workload.
  golden="$1"
  # A relative golden is relative to where the caller ran the script: the
  # script changes directory below, and CI passes a repo-root path.
  if [[ "$golden" != /* ]]; then
    golden="$caller_pwd/$golden"
  fi
  if [[ ! -f "$golden" ]]; then
    echo "golden log not found: $golden" >&2
    exit 1
  fi
  rows="${INFINITY_BENCH_ROWS:-20000}"
  # The golden numbers are best-of-several; a single run carries the full
  # ±20% machine noise. Take the best of three, per phase, so the comparison
  # is against the same quantity.
  runs="${INFINITY_BENCH_RUNS:-3}"
  data="$scratch/gate-e-data/infinity-bench"
  cargo build -q --release -p cli || exit 1
  latest_runs=()
  for i in $(seq 1 "$runs"); do
    out="$scratch/infinity-bench.run$i.log"
    rm -rf "$data"
    "$here/../target/release/infinity" serve "$data" \
      >"$scratch/infinity-bench-server.log" 2>&1 &
    srv=$!
    trap 'kill "$srv" 2>/dev/null' EXIT
    sleep 4
    go -C "$root/go" run ./cmd/sdk_benchmark 127.0.0.1 23817 "$rows" \
      | tee "$out" || status=1
    kill "$srv" 2>/dev/null
    wait "$srv" 2>/dev/null || true
    trap - EXIT
    latest_runs+=("$out")
  done
  cp "${latest_runs[0]}" "$latest"
  echo "golden: $golden"
  python3 "$checker" "$golden" "${latest_runs[@]}" || status=1
else
  # No golden: a within-machine regression detector over the CLI driver.
  run_bench() {
    cargo run -q --release -p cli -- bench "$scratch/gate-e-self/infinity-bench" \
      "${INFINITY_BENCH_ROWS:-2000}" | tee "$1"
  }
  run_bench "$latest" || status=1
  golden="$scratch/infinity-bench.golden.log"
  echo "no golden passed — establishing a self-baseline at $golden"
  cp "$latest" "$golden"
  run_bench "$latest" || status=1
  python3 "$checker" "$golden" "$latest" || status=1
fi

if command -v go >/dev/null 2>&1; then
  echo "== Gate E (Go HNSW benchmark) =="
  hnsw_data="$scratch/gate-e-hnsw"
  rm -rf "$hnsw_data"
  "$here/../target/release/infinity" serve "$hnsw_data" >"$scratch/infinity-hnsw-server.log" 2>&1 &
  hnsw_srv=$!
  trap 'kill "$hnsw_srv" 2>/dev/null' EXIT
  go -C "$root/go" run ./cmd/hnsw_benchmark \
    -host 127.0.0.1 -port 23817 -dataset synthetic \
    -rows "${INFINITY_BENCH_ROWS:-20000}" -num-queries 200 -threads 8 -multi-queries 1000 -ci \
    | tee "$scratch/infinity-hnsw-bench.log" || status=1
  kill "$hnsw_srv" 2>/dev/null
  wait "$hnsw_srv" 2>/dev/null || true
  trap - EXIT
fi

echo "== Gate E result: $([[ $status -eq 0 ]] && echo PASS || echo FAIL) =="
exit $status
