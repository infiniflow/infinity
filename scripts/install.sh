#!/usr/bin/env bash

# Install an Infinity tarball.
#
# The Linux packages are installed by dpkg/rpm; this is what macOS gets instead,
# and what a Linux host uses when it prefers an unpack over a package manager.
#
# The tarball contains `<top>/usr/...`. Linux installs under `/usr` by default
# and `--prefix DIR` re-roots the tree to `DIR/usr`, including the systemd unit.
# macOS installs under `/usr/local` by default and `--prefix DIR` places `bin`,
# `etc` and `lib` directly under DIR. Use the same prefix when uninstalling.
#
#   sudo ./install.sh                     # /usr on Linux, /usr/local on macOS
#   ./install.sh --prefix ~/infinity       # install into a writable directory
#   sudo ./install.sh --uninstall
#
# Dictionaries are installed below the same prefix as the rest of the package.
# Set INFINITY_RESOURCE_PATH to the installed dictionary directory when using
# a runtime outside /usr or the dictionaries bundled with infinity-dev.

set -euo pipefail

C_RED='\033[0;31m'
C_GREEN='\033[0;32m'
C_RESET='\033[0m'

die() { echo -e "${C_RED}Error: $1${C_RESET}" >&2; exit 1; }
ok()  { echo -e "${C_GREEN}✓ $1${C_RESET}"; }

PLATFORM="$(uname -s)"
ROOT=""
if [[ "$PLATFORM" == Darwin ]]; then
    ROOT=/usr/local
fi
UNINSTALL=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)     ROOT="${2:-}"; shift 2 ;;
        --prefix=*)   ROOT="${1#*=}"; shift ;;
        --uninstall)  UNINSTALL=1; shift ;;
        -h|--help)
            sed -n '3,/^set -e/{ /^set -e/d; s/^# \{0,1\}//; p; }' "$0"
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done
PREFIX="${ROOT%/}"
if [[ "$PLATFORM" == Darwin ]]; then
    [[ -n "$PREFIX" ]] || die "pass a macOS installation prefix such as /usr/local"
else
    PREFIX="$PREFIX/usr"
fi

# The payload sits beside this script, so the tarball can be unpacked anywhere:
# the layout is <top>/usr/..., and this file is at <top>/.
TOP="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ -d "$TOP/usr" ]] || die "no usr/ beside this script; unpack the whole tarball"

# Every path this installs, listed once so --uninstall removes exactly what was
# added and nothing else. Paths are relative to $TOP, and map from usr/ in the
# archive to the platform's installation prefix.
# The operator's config is preserved on upgrade; every other file is replaced.
# A fresh install writes the packaged default.
CONFIG_REL="usr/etc/infinity_conf.toml"

# The list is built with a `while read` loop rather than `mapfile`, which macOS's
# stock bash 3.2 does not have.
FILES=()
while IFS= read -r rel; do FILES+=("$rel"); done < <(cd "$TOP" && find usr -type f | sort)
DIRS=()
while IFS= read -r rel; do DIRS+=("$rel"); done < <(cd "$TOP" && find usr -type d | sort)

if [[ -n "$UNINSTALL" ]]; then
    for rel in "${FILES[@]}"; do
        # An uninstall keeps the operator's config; it is theirs to edit.
        if [[ "$rel" == "$CONFIG_REL" ]]; then
            rm -f "$PREFIX/${rel#usr/}.default"
            continue
        fi
        rm -f "$PREFIX/${rel#usr/}"
    done
    # Reverse order: a directory is only removed once it is empty, and `|| true`
    # because one that another package also owns must stay.
    for (( i=${#DIRS[@]}-1; i>=0; i-- )); do
        rel="${DIRS[i]}"
        [[ "$rel" == usr/* ]] || continue
        rmdir "$PREFIX/${rel#usr/}" 2>/dev/null || true
    done
    ok "removed the Infinity files under $PREFIX"
    exit 0
fi

for rel in "${FILES[@]}"; do
    dest="$PREFIX/${rel#usr/}"
    # Keep an operator's edited config across an upgrade; a fresh install still
    # writes the packaged default.
    if [[ "$rel" == "$CONFIG_REL" && -e "$dest" ]]; then
        ok "keeping $dest and installing the packaged defaults in $dest.default"
        dest="$dest.default"
    fi
    mkdir -p "$(dirname "$dest")"
    # Preserve the mode from the tarball: the engine must stay executable and
    # the config 0644. `install` also replaces an existing file cleanly, which
    # matters on an upgrade where the old binary may still be running.
    mode="$(stat -c '%a' "$TOP/$rel" 2>/dev/null || stat -f '%Lp' "$TOP/$rel")"
    install -m "$mode" "$TOP/$rel" "$dest"
done

ok "installed the Infinity files under $PREFIX"
if [[ "$PLATFORM" == Linux && -f "$TOP/usr/lib/systemd/system/infinity.service" ]]; then
    echo "Before starting the systemd service, ensure the infinity account exists"
    echo "and owns its writable working directory /var/infinity on the target host."
fi
if [[ -d "$TOP/usr/share/infinity/resource" ]]; then
    echo "Analyzer dictionaries are installed in $PREFIX/share/infinity/resource."
    if [[ "$PREFIX" != /usr ]]; then
        echo "Run this before starting the engine:"
        printf '  export INFINITY_RESOURCE_PATH=%q\n' "$PREFIX/share/infinity/resource"
    fi
elif [[ -d "$TOP/usr/share/infinity-dev/resource" ]]; then
    echo "Analyzer dictionaries are installed in $PREFIX/share/infinity-dev/resource."
fi
