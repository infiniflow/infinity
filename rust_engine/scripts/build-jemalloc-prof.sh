#!/usr/bin/env bash
# Build the engine with jemalloc as the allocator, so a run can take a heap
# profile and say which allocation path is holding memory.
#
# `tikv-jemalloc-sys` runs jemalloc's `configure` with `--prefix=$OUT_DIR`, and
# this toolchain installs the library into `$OUT_DIR/lib64` while the crate's
# link directive names `$OUT_DIR/lib`. The build then fails with
#
#     could not find native static library `jemalloc_pic`
#
# There is no environment variable or feature to change the libdir, and the
# crate's own build script cannot be reached from ours (cargo compiles a
# dependency's lib before a dependent's build script runs, so by the time we
# could add a link search it has already failed). A symlink is the fix, and it
# has to exist before the link step - hence this script, which creates it and
# then builds.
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
# fail at the link, and all it has to do is make cargo unpack and configure
# jemalloc so `out/lib64` exists.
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
  for cfg in "$root/.cargo/config.toml" "${CARGO_HOME:-$HOME/.cargo}/config.toml"; do
    [ -f "$cfg" ] || continue
    triple="$(sed -n 's/^[[:space:]]*target[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$cfg" | head -1)"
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

# `<build_root>/<profile>/build/tikv-jemalloc-sys/<hash>/out/lib64` is what the
# crate installs into; the link directive looks in `out/lib`. Link every one of
# them: a hash directory per feature/version combination, and more than one may
# exist, so the hash level is globbed rather than assumed.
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
