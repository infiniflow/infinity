#!/usr/bin/env bash
# Enable heap sampling and SIGUSR2 snapshots in the jemalloc-backed CLI.
#
# Usage:
#   scripts/build-jemalloc-prof.sh [--release | --profile <name>] [extra cargo args]
#
# `--profile profiling` is the one that produces `file:line` in `jeprof`: the
# `profiling` profile sets `debug = 1` and keeps the symbols (see the workspace
# Cargo.toml), while `--release` has `.symtab` only, so a heap profile resolves
# to function names with `cgu:?` instead of a source line.
#
# The binary lands in target/<profile>/infinity. Run it with the profiler on.
# The variable is `_RJEM_MALLOC_CONF`, not `MALLOC_CONF`: the sys crate builds
# jemalloc with `--with-jemalloc-prefix=_rjem_`, and a prefixed build reads
# `_RJEM_` + the usual name. Measured - `MALLOC_CONF` is accepted and ignored,
# and `opt.prof` stays 0.
#
#   mkdir -p ../.scratch
#   _RJEM_MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:$PWD/../.scratch/heap" \
#     target/profiling/infinity -f conf/infinity_conf.toml
#
# `kill -USR2 <pid>` writes a snapshot while the server runs, and
# `jeprof --show_bytes --lines --base a.heap b.heap <binary>` shows what grew
# between two of them (see crates/alloc-jemalloc/src/lib.rs for the full recipe).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(dirname "$here")"
cd "$root"

profile_flag=""
profile_name="release"
cargo_extra=()
while [ $# -gt 0 ]; do
  case "$1" in
    --release) profile_flag="--release"; profile_name="release"; shift ;;
    # `--profile <name>` is two arguments, so it has to be consumed as a pair -
    # passing the bare `--profile` through to cargo makes it read the *next*
    # argument as its value and silently build the wrong thing.
    --profile) profile_flag="--profile $2"; profile_name="$2"; shift 2 ;;
    *) cargo_extra+=("$1"); shift ;;
  esac
done
# `--release` and `--profile <name>` are the same cargo flag spelled two ways;
# the binary path below depends on which one was given.
if [ -z "$profile_flag" ]; then
  profile_name="debug"
fi

# Resolve the final binary path for the run command below.
target_dir=""
for ((i = 0; i < ${#cargo_extra[@]}; i++)); do
  case "${cargo_extra[$i]}" in
    --target-dir) target_dir="${cargo_extra[$((i + 1))]}" ;;
    --target-dir=*) target_dir="${cargo_extra[$i]#--target-dir=}" ;;
  esac
done
if [ -z "$target_dir" ]; then
  # `cargo metadata` reports the effective directory, so it covers
  # `CARGO_TARGET_DIR` and the config file. It does not take `--target-dir`,
  # which is why that is read above.
  target_dir="$(cargo metadata --format-version 1 --no-deps 2>/dev/null \
    | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -1)"
fi
[ -n "$target_dir" ] || target_dir="target"

# An explicit `--target <triple>` (or `build.target` / `CARGO_BUILD_TARGET`)
# puts everything one level deeper, in `<target_dir>/<triple>/<profile>/`, even
# when the triple is the host's.
target_triple=""
for ((i = 0; i < ${#cargo_extra[@]}; i++)); do
  case "${cargo_extra[$i]}" in
    --target) target_triple="${cargo_extra[$((i + 1))]}" ;;
    --target=*) target_triple="${cargo_extra[$i]#--target=}" ;;
  esac
done
if [ -z "$target_triple" ]; then
  target_triple="${CARGO_BUILD_TARGET:-}"
fi
if [ -z "$target_triple" ]; then
  # `cargo metadata` does not report `build.target`, and `cargo config get` is
  # nightly-only, so read the file directly. Only the simple `target = "..."`
  # form is supported.
  #
  # The key is read only from the `[build]` table. A bare
  # `sed -n 's/^target = .../p'` would also match `target` under `[env]` (a
  # legitimate variable name there), and Cargo does not treat that as a build
  # triple - the build would then print a path under `target/production/`.
  for cfg in "$root/.cargo/config.toml" "${CARGO_HOME:-$HOME/.cargo}/config.toml"; do
    [ -f "$cfg" ] || continue
    # POSIX awk only: `\047`/`\x27` are gawk extensions, so the quote is
    # built with `sprintf("%c", 39)` instead.
    triple="$(awk '
      BEGIN { dq = sprintf("%c", 34); sq = sprintf("%c", 39) }
      /^[[:space:]]*\[/ {
        # `[build] # native target` is valid TOML, so drop a trailing comment
        # before comparing the header.
        header = $0
        sub(/[[:space:]]*#.*$/, "", header)
        in_build = (header ~ /^[[:space:]]*\[build\][[:space:]]*$/)
        next
      }
      in_build && /^[[:space:]]*target[[:space:]]*=/ {
        eq = index($0, "=")
        v = substr($0, eq + 1)
        sub(/^[[:space:]]+/, "", v)
        first = substr(v, 1, 1)
        if (first == dq || first == sq) {
          rest = substr(v, 2)
          at = index(rest, first)
          if (at == 0) next
          v = substr(rest, 1, at - 1)
        } else {
          sub(/[[:space:]].*$/, "", v)
        }
        print v
        exit
      }
    ' "$cfg")"
    if [ -n "$triple" ]; then
      target_triple="$triple"
      break
    fi
  done
fi
build_root="$target_dir"
if [ -n "$target_triple" ]; then
  build_root="$target_dir/$target_triple"
fi

echo "== building"
cargo build -p cli --bin infinity --features jemalloc-prof \
  $profile_flag "${cargo_extra[@]}"

bin="$build_root/$profile_name/infinity"
echo "== built $bin"
echo "   run it with: mkdir -p $PWD/../.scratch && _RJEM_MALLOC_CONF=\"prof:true,prof_active:true,prof_prefix:$PWD/../.scratch/heap,lg_prof_sample:19\" $bin -f conf/infinity_conf.toml"
