#!/usr/bin/env bash
# Gate C, nightly: kill -9 soak on a table big enough to have more than one
# segment (8,388,609 rows = the reference's 8192 * 1024 + 1).
#
# What it proves, and why each part is there:
#
#   1. **A committed row is never lost.** `kill -9` lands in the middle of a
#      `COPY`, so the WAL has a prefix the engine never acknowledged finishing;
#      after the restart the rows that were answered are still there.
#   2. **The secondary index has no gap.** The first load publishes index chunks
#      (the memory index dumps every `mem_index_capacity` rows) and leaves a
#      memory tail; a restart must index the tail on top of the published chunks
#      instead of either dropping it or rebuilding everything. Point lookups for
#      three rows of the first load are the assertion.
#   3. **The vector index keeps its rows too.** A `SPANN` index is published as a
#      *chain* of chunks (§5.4): a checkpoint appends the pages it rewrote to the
#      chunk they came from, and a restart assembles the chain from the catalog.
#      A kill -9 in the middle of the vector insert loop must leave: every
#      acknowledged row, no row twice, and a self-query for a row from the base
#      chunk *and* one from a later delta answered.
#
#      **Judged by acknowledged ranges, not by a row count or id contiguity.**
#      Each round's writer starts at a fixed window above the previous one, so
#      the batch that was in flight when the kill landed is never acknowledged
#      and never rewritten - a hole in the ids is the expected shape, not a
#      fault. Comparing `COUNT(*)` against the last acknowledged position
#      instead reads that hole as "rows lost" and "a gap" in every later round
#      (measured: 22 batches, 2200 ids, all of them unacknowledged, reported as
#      loss for three rounds). `acked` is the only thing a check may require.
#   4. **Starting on that much data stays within a budget**, measured the way a
#      supervisor sees it: process spawn -> the `serving on` line. A restart is
#      only cheap if the recovery path is (this is the nightly form of the
#      `test_mem_bmp`-style failures).
#   5. **The delta write window survives a crash.** A timed `kill -9` almost never
#      lands between "the delta chunk is written" and "the catalog records it",
#      so round 0.5 injects exactly that: `INFINITY_CRASH_SPANN_DELTA` aborts the
#      process there (the page-tree writer's `engine.rs` hook). The restart must
#      find every acknowledged row, the orphan chunk must be swept, and the next
#      checkpoint must publish those rows again.
#   6. **All six index kinds over one table** (§8.2 item 2). A row written after
#      the checkpoint is covered by no chunk of any kind; each has to answer it
#      after a kill -9, and again after the next `FLUSH DATA` publishes it.
#
# Everything speaks the HTTP front end (`POST /query`), so the soak needs no SDK
# and no pytest - just curl and python3.
#
#   rust_engine/scripts/soak_kill9.sh                       # nightly shape
#   rust_engine/scripts/soak_kill9.sh --rows=20000 --rounds=2   # local smoke
#
# Flags (defaults come from the environment of the same name):
#   --rows=N          rows the first COPY loads        (SOAK_ROWS, 8388609)
#   --extra=N         rows the killable COPY appends   (SOAK_EXTRA_ROWS, 262144)
#   --vectors=N       rows in the vector table         (SOAK_VECTOR_ROWS, 20000)
#   --vector-extra=N  vector rows a round appends      (SOAK_VECTOR_EXTRA, 2000)
#                     (round 0.5's delta, and each kill round's writer)
#   --rounds=N        kill -9 rounds                   (SOAK_ROUNDS, 5)
#   --startup-limit=N startup budget, seconds/restart  (SOAK_STARTUP_LIMIT_S, 120)
#   --dir=PATH        work directory                   (SOAK_DIR, .scratch/soak-kill9)
#   --port=N          Thrift port                      (SOAK_PORT, 23817)
#   --http-port=N     HTTP port                        (SOAK_HTTP_PORT, 23820)
#   --seed=N          kill-delay RNG seed              (SOAK_SEED, 20261116)
#   --bin=PATH        server binary               (INFINITY_SERVER_BIN, target/release/infinity)
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"

bin="${INFINITY_SERVER_BIN:-$root/rust_engine/target/release/infinity}"
rows="${SOAK_ROWS:-8388609}"
extra="${SOAK_EXTRA_ROWS:-262144}"
vectors="${SOAK_VECTOR_ROWS:-20000}"
vector_extra="${SOAK_VECTOR_EXTRA:-2000}"
rounds="${SOAK_ROUNDS:-5}"
limit="${SOAK_STARTUP_LIMIT_S:-120}"
dir="${SOAK_DIR:-$root/.scratch/soak-kill9}"
port="${SOAK_PORT:-23817}"
http="${SOAK_HTTP_PORT:-23820}"
seed="${SOAK_SEED:-20261116}"

while [ $# -gt 0 ]; do
  case "$1" in
    --rows=*) rows="${1#*=}" ;;
    --extra=*) extra="${1#*=}" ;;
    --vectors=*) vectors="${1#*=}" ;;
    --vector-extra=*) vector_extra="${1#*=}" ;;
    --rounds=*) rounds="${1#*=}" ;;
    --startup-limit=*) limit="${1#*=}" ;;
    --dir=*) dir="${1#*=}" ;;
    --port=*) port="${1#*=}" ;;
    --http-port=*) http="${1#*=}" ;;
    --seed=*) seed="${1#*=}" ;;
    --bin=*) bin="${1#*=}" ;;
    -h|--help) sed -n '2,50p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

fail=0
srv=""
startup_ms=""

# `serve` takes the Thrift address on the command line but the HTTP port from
# the environment, and a bind failure on either is fatal - so a run cannot
# silently talk to somebody else's server on the default port.
export INFINITY_HTTP_BIND="127.0.0.1:${http}"

say() { echo "== $*"; }
bad() {
  echo "FAIL: $*" >&2
  fail=1
}
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }

cleanup() { kill -9 "$srv" 2>/dev/null; }
trap cleanup EXIT

# The first cell of the first row, or `ERR:<reason>` - the HTTP envelope for a
# failed statement carries `error`, not a row set.
reply_value() {
  python3 -c '
import json, sys
raw = sys.stdin.read()
try:
    doc = json.loads(raw)
except Exception:
    print("ERR:unparseable reply: " + raw[:200])
    raise SystemExit(0)
if "error" in doc:
    print("ERR:" + str(doc["error"]))
else:
    rows = doc.get("rows") or []
    print("" if not rows or not rows[0] else str(rows[0][0]))
'
}

# q_file <body> — one request, the JSON body read from a file.
#
# The body travels **through the filesystem, never argv**: a statement covering
# a whole crash round is megabytes, and handing it to python as an argument dies
# with `/usr/local/bin/python3: Argument list too long` before the server sees a
# byte of it (measured: the round-0.5 INSERT of `--vector-extra=20000`, which
# made every later vector check report rows "lost").
q_file() {
  curl -sS -m 3600 -X POST "http://127.0.0.1:${http}/query" --data-binary @"$1" | reply_value
}

# q <sql> — a statement small enough to be built here. `vec_batch` below is the
# path for one that is not.
q() {
  local body="$dir/.payload-$$.json"
  python3 -c 'import json,sys; open(sys.argv[2], "w").write(json.dumps({"sql": sys.argv[1]}))' \
    "$1" "$body" || { echo "ERR:cannot build the request body"; return; }
  q_file "$body"
}

run() {
  local out
  out=$(q "$1")
  case "$out" in ERR:*) bad "statement failed: $1 -> ${out#ERR:}" ;; esac
}

count() {
  local out
  out=$(q "$1")
  case "$out" in
    ERR:*)
      bad "count failed: $1 -> ${out#ERR:}"
      echo -1
      ;;
    *) echo "$out" ;;
  esac
}

# start <tag> — spawn the server and wait for the readiness line, timing it.
start() {
  local tag="$1"
  local log="$dir/server-$tag.log"
  local begin deadline
  begin=$(now_ms)
  "$bin" serve "$dir/db" "127.0.0.1:$port" >"$log" 2>&1 &
  srv=$!
  deadline=$(( $(date +%s) + limit ))
  while ! grep -q "serving on" "$log" 2>/dev/null; do
    if ! kill -0 "$srv" 2>/dev/null; then
      bad "$tag: the server exited before it was ready: $(tail -n 3 "$log" | tr '\n' ' ')"
      srv=""
      return 1
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      bad "$tag: started in less than ${limit}s? the readiness line never appeared: $log"
      return 1
    fi
    sleep 0.2
  done
  startup_ms=$(( $(now_ms) - begin ))
  echo "   $tag: startup ${startup_ms} ms"
  if [ "$startup_ms" -gt $(( limit * 1000 )) ]; then
    bad "$tag: startup ${startup_ms} ms is over the ${limit} ms budget"
  fi
  return 0
}

stop() {
  kill -9 "$srv" 2>/dev/null
  wait "$srv" 2>/dev/null
  srv=""
}

# vec_gen <path> <count> — `(id, [v...])` tuples, one per line, for `INSERT INTO
# vec VALUES`. Deterministic per id, so `vec_literal` can reproduce a row's
# vector without reading the table: a self-query must come back as that row.
vec_gen() {
  python3 - "$1" "$2" <<'PY'
import random, sys

path, count = sys.argv[1], int(sys.argv[2])
with open(path, "w", buffering=1 << 20) as out:
    for i in range(count):
        rng = random.Random(i)
        body = ",".join(f"{rng.uniform(-1.0, 1.0):.6f}" for _ in range(8))
        out.write(f"({i}, [{body}])\n")
PY
}

# vec_literal <id> — the vector `vec_gen` gave that row.
vec_literal() {
  python3 - "$1" <<'PY'
import random, sys

rng = random.Random(int(sys.argv[1]))
print("[" + ",".join(f"{rng.uniform(-1.0, 1.0):.6f}" for _ in range(8)) + "]")
PY
}

# vec_body <first> <count> <out> — the `{"sql": "INSERT ..."}` body of one
# transaction, written to a file so its size is not bounded by argv (see
# `q_file`).
vec_body() {
  python3 - "$dir/vec-values.txt" "$1" "$2" "$3" <<'PY'
import json, sys

path, first, count, out = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
with open(path) as src:
    lines = src.read().splitlines()
with open(out, "w") as dst:
    json.dump({"sql": "INSERT INTO vec VALUES " + ",".join(lines[first:first + count]) + ";"}, dst)
PY
}

# vec_batch <first> <count> — one `INSERT`, i.e. one transaction of the loop the
# kill interrupts. Its answer is what makes the ids in `[first, first+count)`
# *acknowledged*; nothing else may be required of the restart.
vec_batch() {
  local body="$dir/.vec-$1-$2.json"
  vec_body "$1" "$2" "$body" || { echo "ERR:cannot build the batch body"; return; }
  q_file "$body"
}

# The id ranges some batch was **answered** for, `"lo:hi"` with `hi` exclusive,
# space separated (bash 3.2 has no empty-array expansion under `set -u`).
#
# This is the whole accounting rule: a `kill -9` cuts a window short, the batch
# in flight is never acknowledged, and the next window starts above it - so a
# hole in the ids is legitimate. What is never legitimate is an acknowledged id
# missing, or an acknowledged id present twice. Counting rows against the last
# acknowledged *position* conflates the two, and one unacknowledged batch then
# makes every later round report "rows lost" and "a gap" forever.
acked=""
acked_add() {
  if [ "$2" -gt "$1" ] 2>/dev/null; then
    acked="$acked $1:$2"
  fi
}

# vec_writer <first> <count> <progress> — one 100-row transaction at a time,
# recording the position **after** each answered batch, so the checks after a
# kill know exactly how far the writer got. The caller reads `<progress>` after
# the process is gone and records `[first, <progress>)` with `acked_add`.
vec_writer() {
  local first="$1" limit=$(( $1 + $2 )) at="$1" n
  echo "$at" >"$3"
  while [ "$at" -lt "$limit" ]; do
    n=$(( limit - at < 100 ? limit - at : 100 ))
    case "$(vec_batch "$at" "$n" 2>/dev/null)" in
      ERR:*) return ;;
    esac
    at=$(( at + n ))
    echo "$at" >"$3"
  done
}

# vec_check <tag> — the vector table after a restart, judged by what was
# acknowledged: every acked range holds exactly its rows, sampled ids of it are
# there exactly once, and a SPANN self-query answers with the row itself (so the
# base chunk and the newest delta are both covered).
vec_check() {
  local tag="$1" pair lo hi at stride total maxid n got
  for pair in $acked; do
    lo=${pair%%:*}
    hi=${pair##*:}
    # The range count catches a range that came back short (or long). The point
    # lookups below catch what it cannot: a duplicate balancing a gap. Eight
    # points per range, not one per batch - a 200k-id range is 2000 batches, and
    # a query each made this check dominate the run (measured: ~2 minutes of
    # `SELECT COUNT(*) WHERE id = ?` per call).
    n=$(count "SELECT COUNT(*) FROM vec WHERE id >= $lo AND id < $hi;")
    [ "$n" = "$((hi - lo))" ] 2>/dev/null ||
      bad "$tag: acknowledged ids $lo..$((hi - 1)): $n of $((hi - lo)) are present"
    stride=$(( (hi - lo) / 8 ))
    [ "$stride" -ge 1 ] || stride=1
    at=$lo
    while [ "$at" -lt "$hi" ]; do
      n=$(count "SELECT COUNT(*) FROM vec WHERE id = $at;")
      [ "$n" = "1" ] || bad "$tag: acknowledged row $at appears $n times"
      at=$(( at + stride ))
    done
    n=$(count "SELECT COUNT(*) FROM vec WHERE id = $((hi - 1));")
    [ "$n" = "1" ] || bad "$tag: acknowledged row $((hi - 1)) appears $n times"
    got=$(q "SELECT id FROM vec SEARCH MATCH VECTOR (v, $(vec_literal "$lo"), 'float', 'l2', 1);")
    [ "$got" = "$lo" ] || bad "$tag: the SPANN index answered '$got' for row $lo"
  done
  total=$(count "SELECT COUNT(*) FROM vec;")
  maxid=$(count "SELECT MAX(id) FROM vec;")
  echo "   $tag: $total vector rows, max id $maxid, acked ranges:${acked:- none}"
}

# gen <path> <count> <first value> — one integer per line, the shape
# `tools/generate_large_import.py` produces for the segment-boundary fixtures.
gen() {
  python3 - "$1" "$2" "$3" <<'PY'
import sys

path, count, first = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
with open(path, "w", buffering=1 << 20) as out:
    for value in range(first, first + count):
        out.write(f"{value}\n")
PY
}

# ---------------------------------------------------------------------------
# Round 0: the dataset every later round recovers.
# ---------------------------------------------------------------------------
mkdir -p "$dir"
# A rerun in the same directory has to start from nothing: a surviving `db/`
# makes the first COPY load its rows a second time (measured: 18,087,938 rows
# for a `--rows=8388609` run), and a stale progress file would be read as this
# run's acknowledged position.
rm -rf "$dir/db" "$dir"/*.csv "$dir"/*.log "$dir"/*.out "$dir"/vec-progress-* \
  "$dir"/.vec-*.json "$dir"/.payload-*.json

say "soak: rows=$rows extra=$extra rounds=$rounds startup budget=${limit}s"
say "binary: $bin"
say "work:   $dir"

say "generating the first load (${rows} rows)"
gen "$dir/rows.csv" "$rows" 0 || { bad "could not write the CSV"; exit 1; }

say "round 0: load, index, checkpoint"
if start "round-0"; then
  run "CREATE TABLE big (c1 INTEGER);"
  run "COPY big FROM '$dir/rows.csv' WITH (DELIMITER ',', FORMAT CSV);"
  got=$(count "SELECT COUNT(*) FROM big;")
  [ "$got" = "$rows" ] || bad "the first COPY loaded $got rows, expected $rows"
  run "CREATE INDEX idx_big ON big (c1);"
  # A checkpoint bounds the replay each restart pays for. The memory index keeps
  # its own chunks (dump at `mem_index_capacity`), so the restart still has a
  # published part plus a tail - the gap case.
  run "FLUSH DATA;"
  # Committed before any kill: every later round must still find these through
  # the index, or the index lost the rows it was supposed to carry.
  for key in 0 $((rows / 2)) $((rows - 1)); do
    n=$(count "SELECT COUNT(*) FROM big WHERE c1 = $key;")
    [ "$n" = "1" ] || bad "pre-kill index lookup for $key answered $n rows"
  done
  stop
fi

# six_check <tag> — the six index kinds over **one** table after a hard stop.
#
# `docs/checkpoint.md` §8.2 item 2, as a nightly assertion: one table carries a
# fulltext, a secondary, an HNSW, a SPANN, a BMP and a PLAID index; the row
# written after the checkpoint is covered by no chunk of any of them. Each kind
# had a restart case of its own, and the failures this work fixed (§5.2's
# thinning, the HNSW span, the secondary gap) were all two kinds disagreeing over
# one table - which no per-kind test could see.
six_check() {
  local tag="$1" spec kind sql got
  for spec in \
    "fulltext|SELECT id FROM six SEARCH MATCH TEXT (body, 'delta', 10);" \
    "hnsw|SELECT id FROM six SEARCH MATCH VECTOR (v, [9.0,9.0,9.0,9.0], 'float', 'l2', 1);" \
    "spann|SELECT id FROM six SEARCH MATCH VECTOR (v2, [9.0,9.0,9.0,9.0], 'float', 'l2', 1);" \
    "bmp|SELECT id FROM six SEARCH MATCH SPARSE (s, [9:1.0], 'ip', 1);" \
    "plaid|SELECT id FROM six SEARCH MATCH TENSOR (tv, [[9.0,9.0,9.0,9.0]], 'float', 'maxsim', 'topn=1');" \
    "secondary|SELECT id FROM six WHERE id = 4;"
  do
    kind="${spec%%|*}"
    sql="${spec#*|}"
    got=$(q "$sql")
    [ "$got" = "4" ] ||
      bad "$tag: $kind answered '$got' for the row written after the checkpoint"
  done
  echo "   $tag: six index kinds answered the uncovered row"
}

# Round 0.4: the shapes above are per kind. This one is over one table, and it
# stops the server with no shutdown dump - the state §5.2 calls "permanently
# thin" when a kind rebuilds nothing at open.
say "round 0.4: six index kinds over one table, kill -9 after an unflushed row"
if start "six-0"; then
  run "CREATE TABLE six (id INTEGER, body VARCHAR, v EMBEDDING(FLOAT,4), \
       v2 EMBEDDING(FLOAT,4), s SPARSE(FLOAT,10), tv TENSOR(FLOAT,4));"
  run "INSERT INTO six VALUES \
       (1,'alpha1',[0.0,0.0,0.0,0.0],[1.0,0.0,0.0,0.0],[1:1.0],[[1.0,0.0,0.0,0.0]]), \
       (2,'alpha2',[0.0,0.0,0.0,0.0],[1.0,0.0,0.0,0.0],[2:1.0],[[1.0,0.0,0.0,0.0]]), \
       (3,'alpha3',[0.0,0.0,0.0,0.0],[1.0,0.0,0.0,0.0],[3:1.0],[[1.0,0.0,0.0,0.0]]);"
  run "CREATE INDEX six_ft ON six (body) USING FULLTEXT;"
  run "CREATE INDEX six_sec ON six (id);"
  run "CREATE INDEX six_h ON six (v) USING HNSW;"
  run "CREATE INDEX six_sp ON six (v2) USING SPANN WITH \
       (min_rows = 1, metric='l2', max_partition_size=8);"
  run "CREATE INDEX six_b ON six (s) USING BMP;"
  run "CREATE INDEX six_p ON six (tv) USING PLAID;"
  # The checkpoint publishes the first three rows into every kind.
  run "FLUSH DATA;"
  # This row is in the WAL and the tails only: no chunk of any kind covers it.
  run "INSERT INTO six VALUES \
       (4,'delta',[9.0,9.0,9.0,9.0],[9.0,9.0,9.0,9.0],[9:1.0],[[9.0,9.0,9.0,9.0]]);"
  stop
fi
if start "six-1"; then
  six_check "six after kill -9"
  # And the dump publishes it, so the recovery leaves no residue.
  run "FLUSH DATA;"
  six_check "six after re-dump"
  stop
fi

# The vector table: filled in small transactions, because the kill has to land
# between two of them - a single statement is either committed or not, while the
# point of the soak is the boundary (mem index, checkpoint, chunk chain).
if [ "$vectors" -gt 0 ]; then
  say "round 0: load $vectors vectors, build the SPANN chain"
  # One batch more than the kill rounds use: the injected-crash round below
  # consumes it, and the kill rounds then start after it.
  vec_gen "$dir/vec-values.txt" $((vectors + (rounds + 1) * vector_extra)) ||
    bad "cannot write the vector values"
  if start "vectors-0"; then
    run "CREATE TABLE vec (id INTEGER, v EMBEDDING(FLOAT,8));"
    # Nothing is killed here, so the load runs in larger transactions (200 rows)
    # and every one of them is checked: a statement that fails would otherwise
    # be read as "the rows went missing after the restart".
    first=0
    while [ "$first" -lt "$vectors" ]; do
      n=$(( vectors - first < 200 ? vectors - first : 200 ))
      out=$(vec_batch "$first" "$n")
      case "$out" in ERR:*) bad "vec load $first..$((first + n - 1)) failed: ${out#ERR:}" ;; esac
      first=$((first + n))
    done
    acked_add 0 "$vectors"
    run "CREATE INDEX idx_vec ON vec (v) USING SPANN WITH \
         (min_rows = 1, metric='l2', max_partition_size=32, num_centroids=64);"
    run "FLUSH DATA;"
    vec_check "round 0"
    stop
  fi
fi

# ---------------------------------------------------------------------------
# Round 0.5: the delta checkpoint's write window, injected instead of timed.
#
# `INFINITY_CRASH_SPANN_DELTA` aborts the process between "the delta chunk is
# written" and "the catalog names it" - the one window of the page-tree writer a
# random `kill -9` almost never lands in. Afterwards: every acknowledged row, no
# acknowledged id missing and none twice (the orphan chunk is swept because no
# record lists it), and the next checkpoint publishing those rows again.
# ---------------------------------------------------------------------------
if [ "$vectors" -gt 0 ] && [ "$vector_extra" -gt 0 ]; then
  say "round 0.5: crash between writing a delta chunk and recording it"
  export INFINITY_CRASH_SPANN_DELTA=1
  progress="$dir/vec-progress-0"
  if start "crash-delta"; then
    # The same 100-row writer the kill rounds use, so the rows this round may
    # require are the ones the server actually answered - the crash can take it
    # in the middle of the window, and an insert of the whole window in one
    # statement both overflows argv and claims rows nobody confirmed.
    vec_writer "$vectors" "$vector_extra" "$progress" &
    vwriter=$!
    wait "$vwriter" 2>/dev/null
    acked_add "$vectors" "$(cat "$progress")"
    out=$(q "FLUSH DATA;")
    case "$out" in
      ERR:* | "") echo "   the server died in the delta write window" ;;
      *) bad "the injected crash did not fire (FLUSH answered '$out')" ;;
    esac
    stop
  fi
  unset INFINITY_CRASH_SPANN_DELTA
  if start "crash-delta-restart"; then
    vec_check "crash-delta"
    # The rows the orphan chunk described are published by the next pass.
    run "FLUSH DATA;"
    vec_check "crash-delta re-published"
    stop
  fi
fi

# ---------------------------------------------------------------------------
# Rounds 1..n: restart, verify, then kill -9 in the middle of a COPY.
# ---------------------------------------------------------------------------
i=1
while [ "$i" -le "$rounds" ]; do
  say "round $i: restart, verify, kill -9 during a COPY"
  if ! start "round-$i"; then
    break
  fi

  total=$(count "SELECT COUNT(*) FROM big;")
  if [ "$total" -lt "$rows" ] 2>/dev/null; then
    bad "round $i: committed rows lost ($total < $rows)"
  fi
  for key in 0 $((rows / 2)) $((rows - 1)); do
    n=$(count "SELECT COUNT(*) FROM big WHERE c1 = $key;")
    [ "$n" = "1" ] || bad "round $i: the index no longer answers $key ($n rows)"
  done
  if [ "$vectors" -gt 0 ]; then
    vec_check "round $i"
  fi

  # The COPY the kill interrupts. Its values start above the first load, so it
  # can never make one of the checks above answer twice.
  gen "$dir/extra-$i.csv" "$extra" $(( rows * (i + 1) )) || bad "round $i: cannot write the extra CSV"
  payload=$(python3 -c 'import json,sys; print(json.dumps({"sql": sys.argv[1]}))' \
    "COPY big FROM '$dir/extra-$i.csv' WITH (DELIMITER ',', FORMAT CSV);")
  ( curl -sS -m 3600 -X POST "http://127.0.0.1:${http}/query" --data-binary "$payload" \
      >"$dir/copy-$i.out" 2>&1 ) &
  copier=$!
  # The vector loop the same kill interrupts: one 100-row `INSERT` per
  # transaction, each answered batch recorded, so the checks after the restart
  # know what was committed. The window is forward-only - each round starts at
  # `vectors + i * vector_extra`, never at the position the last round reached -
  # because the batch that was in flight is not acknowledged and re-inserting it
  # could duplicate a row the server did commit. What it leaves behind is a
  # legitimate hole, which is why the checks below judge `acked` ranges instead
  # of a row count.
  vfirst=$(( vectors + i * vector_extra ))
  progress="$dir/vec-progress-$i"
  vec_writer "$vfirst" "$vector_extra" "$progress" &
  vwriter=$!
  delay=$(python3 -c "import random; random.seed($seed + $i); print(round(random.uniform(0.5, 4.0), 2))")
  sleep "$delay"
  echo "   killing after ${delay}s of COPY"
  stop
  wait "$copier" 2>/dev/null
  wait "$vwriter" 2>/dev/null
  committed=$(cat "$progress" 2>/dev/null || echo "$vfirst")
  echo "   vector ids $vfirst..$((committed - 1)) were acknowledged ($((committed - vfirst)) rows)"
  acked_add "$vfirst" "$committed"
  i=$((i + 1))
done

# The last round's kill is never followed by a restart inside the loop, so the
# rows it left acknowledged are the one set nothing above has checked. This is
# the phase that judges them - without it the final kill could lose its tail and
# the run would still print PASS.
if [ -n "$acked" ]; then
  say "final: restart, verify what the last kill acknowledged"
  if start "final"; then
    vec_check "final"
    stop
  fi
fi

say "result: $([ "$fail" -eq 0 ] && echo PASS || echo FAIL) (logs in $dir)"
exit "$fail"
