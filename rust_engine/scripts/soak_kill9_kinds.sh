#!/usr/bin/env bash
# Per-kind crash recovery: six tables, one index kind each, killed together.
#
# `soak_kill9.sh` proves the whole engine survives a `kill -9` over a large
# dataset. This script answers a narrower question, one kind at a time: after a
# hard stop, does **this kind** still hold every acknowledged row and still
# answer for it? Every round kills the server between two acknowledged inserts,
# so each kind has to recover a tail that no chunk covers, and the assertions
# name the kind that failed instead of "the restart".
#
#   rust_engine/scripts/soak_kill9_kinds.sh                    # 5 rounds, 25 rows
#   rust_engine/scripts/soak_kill9_kinds.sh --rounds=10 --per=100
#
# Flags (defaults come from the environment of the same name):
#   --rounds=N   kill -9 rounds                (KINDS_ROUNDS, 5)
#   --per=N      rows each round appends       (KINDS_PER_ROUND, 25)
#   --limit=N    startup budget, seconds       (KINDS_STARTUP_LIMIT_S, 120)
#   --dir=PATH   work directory                (KINDS_DIR, .scratch/soak-kinds)
#   --port=N     Thrift port                   (KINDS_PORT, 23927)
#   --http-port=N HTTP port                    (KINDS_HTTP_PORT, 23930)
#   --bin=PATH   server binary                 (INFINITY_SERVER_BIN, target/release/infinity)
#
# Each round reports one line per kind, so a failure says which one:
#
#   round 2: fulltext ok, secondary ok, hnsw ok, spann ok, bmp ok, plaid ok
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"

bin="${INFINITY_SERVER_BIN:-$root/rust_engine/target/release/infinity}"
rounds="${KINDS_ROUNDS:-5}"
per="${KINDS_PER_ROUND:-25}"
limit="${KINDS_STARTUP_LIMIT_S:-120}"
dir="${KINDS_DIR:-$root/.scratch/soak-kinds}"
port="${KINDS_PORT:-23927}"
http="${KINDS_HTTP_PORT:-23930}"

while [ $# -gt 0 ]; do
  case "$1" in
    --rounds=*) rounds="${1#*=}" ;;
    --per=*) per="${1#*=}" ;;
    --limit=*) limit="${1#*=}" ;;
    --dir=*) dir="${1#*=}" ;;
    --port=*) port="${1#*=}" ;;
    --http-port=*) http="${1#*=}" ;;
    --bin=*) bin="${1#*=}" ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

export INFINITY_HTTP_BIND="127.0.0.1:${http}"

fail=0
srv=""

say() { echo "== $*"; }
bad() {
  echo "FAIL: $*" >&2
  fail=1
}
cleanup() { kill -9 "$srv" 2>/dev/null; }
trap cleanup EXIT

# The first cell of the first row, or `ERR:<reason>`.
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
    rows = doc.get("rows") or []
    print("" if not rows or not rows[0] else str(rows[0][0]))
'
}

# Every first cell, one per line - the shape a `SEARCH` assertion needs, because
# a kind may legitimately answer more than the row asked about.
q_all() {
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
    print("ERR:" + str(doc["error"])); raise SystemExit(0)
for row in (doc.get("rows") or []):
    print("" if not row else str(row[0]))
'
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

start() {
  local tag="$1"
  local log="$dir/server-$tag.log"
  local begin deadline
  begin=$(python3 -c 'import time; print(int(time.time()*1000))')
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
      bad "$tag: the readiness line never appeared: $log"
      return 1
    fi
    sleep 0.2
  done
  local took=$(( $(python3 -c 'import time; print(int(time.time()*1000))') - begin ))
  echo "   $tag: startup ${took} ms"
  return 0
}

stop() {
  kill -9 "$srv" 2>/dev/null
  wait "$srv" 2>/dev/null
  srv=""
}

# The six kinds, their tables, and the statement that must answer for a row id.
kinds="fulltext secondary hnsw spann bmp plaid"

table_of() {
  case "$1" in
    fulltext) echo ft ;;
    secondary) echo sc ;;
    hnsw) echo hn ;;
    spann) echo sp ;;
    bmp) echo bm ;;
    plaid) echo pl ;;
  esac
}

# rows_of <kind> <first> <count> - one `INSERT` per row, i.e. one transaction
# each, so a kill leaves a known prefix acknowledged.
rows_of() {
  python3 - "$1" "$2" "$3" <<'PY'
import sys

kind, first, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
for i in range(first, first + count):
    if kind == "fulltext":
        # A word unique to this row: the query below can only answer it.
        print(f"INSERT INTO ft VALUES ({i}, 'w{i} zeta');")
    elif kind == "secondary":
        print(f"INSERT INTO sc VALUES ({i});")
    elif kind in ("hnsw", "spann"):
        table = "sp" if kind == "spann" else "hn"
        print(f"INSERT INTO {table} VALUES ({i}, [{float(i)},1.0,2.0,3.0]);")
    elif kind == "bmp":
        # Term ids stay inside SPARSE(FLOAT,1000); collisions are fine because
        # the assertion looks for the row in the whole answer set.
        print(f"INSERT INTO bm VALUES ({i}, [{(i % 900) + 1}:1.0]);")
    else:
        print(f"INSERT INTO pl VALUES ({i}, [[{float(i)},1.0,2.0,3.0]]);")
PY
}

# answer_of <kind> <id> - the statement whose answer must contain the row.
answer_of() {
  local kind="$1" id="$2"
  case "$kind" in
    fulltext) echo "SELECT id FROM ft SEARCH MATCH TEXT (body, 'w${id}', 10);" ;;
    secondary) echo "SELECT id FROM sc WHERE id = ${id};" ;;
    hnsw) echo "SELECT id FROM hn SEARCH MATCH VECTOR (v, [${id}.0,1.0,2.0,3.0], 'float', 'l2', 10);" ;;
    spann) echo "SELECT id FROM sp SEARCH MATCH VECTOR (v, [${id}.0,1.0,2.0,3.0], 'float', 'l2', 10);" ;;
    bmp) echo "SELECT id FROM bm SEARCH MATCH SPARSE (s, [$(( (id % 900) + 1 )):1.0], 'ip', 50);" ;;
    plaid) echo "SELECT id FROM pl SEARCH MATCH TENSOR (t, [[${id}.0,1.0,2.0,3.0]], 'float', 'maxsim', 'topn=10');" ;;
  esac
}

# check_kind <tag> <kind> <must_answer> - rows intact (no gap, no duplicate) and
# the kind answers for `must_answer`, the last row whose insert was acknowledged.
check_kind() {
  local tag="$1" kind="$2" first="$3" id="$4" table want total distinct seen
  table=$(table_of "$kind")
  want=$(( id - first + 1 ))
  # Only this round's block `first..id` is asserted: those inserts were
  # acknowledged one by one. The writer the kill interrupted may have got
  # further, and a client that stopped after a dropped connection leaves a hole
  # above this block - a harness artefact, not a lost row.
  total=$(count "SELECT COUNT(*) FROM $table WHERE id >= $first AND id <= $id;")
  [ "$total" = "$want" ] 2>/dev/null ||
    bad "$tag/$kind: this round's block lost rows ($total of $want)"
  distinct=$(count "SELECT COUNT(DISTINCT id) FROM $table WHERE id >= $first AND id <= $id;")
  [ "$distinct" = "$want" ] 2>/dev/null ||
    bad "$tag/$kind: this round's block has duplicate rows ($distinct distinct of $want)"
  seen=$(q_all "$(answer_of "$kind" "$id")")
  case "$seen" in
    ERR:*) bad "$tag/$kind: query failed: ${seen#ERR:}" ;;
    *)
      printf '%s\n' "$seen" | grep -qx "$id" ||
        bad "$tag/$kind: index did not answer row $id (got '$(echo "$seen" | tr '\n' ' ')')"
      ;;
  esac
}

# --- round 0: the six tables and their published indexes ---------------------
mkdir -p "$dir"
rm -rf "$dir/db" "$dir"/*.log

say "kinds: rounds=$rounds per=$per work=$dir"
say "binary: $bin"

if start "round-0"; then
  run "CREATE TABLE ft (id INTEGER, body VARCHAR);"
  run "CREATE TABLE sc (id INTEGER);"
  run "CREATE TABLE hn (id INTEGER, v EMBEDDING(FLOAT,4));"
  run "CREATE TABLE sp (id INTEGER, v EMBEDDING(FLOAT,4));"
  run "CREATE TABLE bm (id INTEGER, s SPARSE(FLOAT,1000));"
  run "CREATE TABLE pl (id INTEGER, t TENSOR(FLOAT,4));"
  for kind in $kinds; do
    rows_of "$kind" 0 10 >"$dir/insert-0-$kind.sql"
    while IFS= read -r sql; do
      run "$sql"
    done <"$dir/insert-0-$kind.sql"
  done
  run "CREATE INDEX ft_i ON ft (body) USING FULLTEXT;"
  run "CREATE INDEX sc_i ON sc (id);"
  run "CREATE INDEX hn_i ON hn (v) USING HNSW;"
  run "CREATE INDEX sp_i ON sp (v) USING SPANN WITH (min_rows = 1, metric='l2', max_partition_size=8);"
  run "CREATE INDEX bm_i ON bm (s) USING BMP;"
  run "CREATE INDEX pl_i ON pl (t) USING PLAID;"
  run "FLUSH DATA;"
  for kind in $kinds; do
    check_kind "round 0" "$kind" 0 9
  done
  stop
fi

# --- rounds 1..n: append, kill, verify --------------------------------------
i=1
while [ "$i" -le "$rounds" ]; do
  if ! start "round-$i"; then
    break
  fi
  # Each round owns two blocks: the acknowledged one and the one the killed
  # writer is filling. The next round starts after both, so a writer that got
  # further than expected never collides with the next round's ids.
  first=$(( 10 + (i - 1) * 2 * per ))
  last=$(( first + per ))
  for kind in $kinds; do
    rows_of "$kind" "$first" "$per" >"$dir/insert-$i-$kind.sql"
    while IFS= read -r sql; do
      run "$sql"
    done <"$dir/insert-$i-$kind.sql"
  done
  acked=$(( last - 1 ))
  # A writer past `acked`, so the kill lands in the middle of work: every kind
  # has an unpublished tail to recover.
  for kind in $kinds; do
    rows_of "$kind" "$last" "$per" >"$dir/extra-$i-$kind.sql"
    ( while IFS= read -r sql; do
        case "$(q "$sql" 2>/dev/null)" in ERR:*) break ;; esac
      done <"$dir/extra-$i-$kind.sql" ) &
  done
  sleep 0.4
  echo "   killing after $per acknowledged rows per kind"
  stop
  wait 2>/dev/null

  if start "round-$i-restart"; then
    line="round $i:"
    for kind in $kinds; do
      before=$fail
      check_kind "round $i" "$kind" "$first" "$acked"
      [ "$fail" -eq "$before" ] && line="$line $kind ok," || line="$line $kind FAILED,"
    done
    echo "  ${line%,}"
    # And the dump publishes the tail, so the next restart has no residue.
    run "FLUSH DATA;"
    for kind in $kinds; do
      check_kind "round $i after dump" "$kind" "$first" "$acked"
    done
    stop
  fi
  i=$(( i + 1 ))
done

say "result: $([ "$fail" -eq 0 ] && echo PASS || echo FAIL) (logs in $dir)"
exit "$fail"
