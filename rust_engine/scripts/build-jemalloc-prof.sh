#!/usr/bin/env bash
# Build the engine with jemalloc as the allocator, so a run can take a heap
# profile and say which allocation path is holding memory.
#
# `tikv-jemalloc-sys` runs jemalloc's `configure` with `--prefix=$OUT_DIR`, then
# links against `$OUT_DIR/lib` (its `build.rs` prints exactly that search path,
# with the comment "cargo hardcodes $OUT_DIR/lib"). On a **bi-arch** distro
# that library can end up in `$OUT_DIR/lib64` instead, and the build fails with
#
#     could not find native static library `jemalloc_pic`
#
# The distro is what moves it. openSUSE (and SUSE, and anything else installing
# a `site-config` package) ships an autoconf site script - here
# `/usr/share/site/x86_64-pc-linux-gnu` - that every `configure` sources. It
# rewrites `libdir` to `${exec_prefix}/lib64` for a 64-bit host, with one
# exception:
#
#     case "$OUT_DIR" in
#     # rust cargo hardcodes $OUT_DIR/lib
#     *cargo* ) ;;                                  # keep lib
#     * ) libdir='${exec_prefix}/lib64' ;;
#     esac
#
# The exception only fires when `OUT_DIR` itself contains the string `cargo`.
# This workspace's target directory is `rust_engine/target/<profile>/build/...`,
# which does not, so the rewrite applies and the two halves disagree. A target
# dir under `~/.cargo` would happen to hit the exception; a distro without the
# site script (Debian, Ubuntu, the usual CI images) never rewrites `libdir` at
# all. That is why an upstream project such as databend builds without a helper
# and this checkout needs one.
#
# Neither jemalloc nor the crate offers a switch for the libdir, and the
# dependency's build script runs before ours could add a link search, so the
# repair has to happen between the two cargo invocations. `ln -s lib64 lib` is
# that repair; it is idempotent, and a tree that already agrees reports
# `linked 0`.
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
#   _RJEM_MALLOC_CONF="prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:$PWD/.scratch/heap" \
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

# Build once with the flag `--keep-going` off: the first attempt is expected to
# fail at the link, and all it has to do is make cargo unpack jemalloc's source,
# run `configure` and `make install_lib_static` - i.e. create the `out/<libdir>`
# the repair below looks at.
echo "== preparing tikv-jemalloc-sys (first pass may fail at the link)"
set +e
cargo build -p cli --bin infinity --no-default-features --features jemalloc-prof \
  $profile_flag "${cargo_extra[@]}" 2>&1 | grep -E "^(error|warning: unused)" | head -5
set -e

# The tree cargo actually built into. `--target-dir`, `CARGO_TARGET_DIR` and a
# `[build] target-dir` in `.cargo/config.toml` all move it away from `target/`,
# and the repair below only helps if it looks where the sys crate was unpacked.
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
# when the triple is the host's. Both the repair and the binary path follow it.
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
  # form matters here; a triple in any other shape is still found by the
  # two-level glob below, which is why the repair looks in **both** layouts
  # rather than trusting this value.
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

# The sys crate's `out/` directory is where `make install_lib_static` put the
# archives. Its `lib` (or `lib64`, when the distro's site script moved it - see
# the header) is what the crate tells rustc to search, and only one of the two
# exists. Link the missing name to the present one.
#
# Every hash directory is visited, not just the current one: a
# feature/version combination leaves its own `tikv-jemalloc-sys-<hash>/out`
# behind, and a stale one can be the tree that is still on a link path.
#
# **Both layouts are scanned** (`<target>/<profile>/build/...` and
# `<target>/<triple>/<profile>/build/...`), not only `build_root`: the triple
# may come from a config shape this script did not parse, and a repair that
# misses the directory leaves the second build failing exactly as the first
# did.
linked=0
for dep_out in "$target_dir"/*/build/tikv-jemalloc-sys/*/out \
  "$target_dir"/*/*/build/tikv-jemalloc-sys/*/out; do
  [ -d "$dep_out/lib64" ] || continue
  if [ ! -e "$dep_out/lib" ]; then
    ln -s lib64 "$dep_out/lib"
    linked=$((linked + 1))
  fi
done
echo "== linked $linked lib64 -> lib under $target_dir"

echo "== building"
cargo build -p cli --bin infinity --no-default-features --features jemalloc-prof \
  $profile_flag "${cargo_extra[@]}"

bin="$build_root/$profile_name/infinity"
echo "== built $bin"
echo "   run it with: _RJEM_MALLOC_CONF=\"prof:true,prof_active:true,prof_prefix:$PWD/.scratch/heap,lg_prof_sample:19\" $bin -f conf/infinity_conf.toml"
