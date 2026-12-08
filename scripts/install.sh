#!/usr/bin/env bash

# Install an Infinity tarball.
#
# The Linux packages are installed by dpkg/rpm; this is what macOS gets instead,
# and what a Linux host uses when it prefers an unpack over a package manager.
#
# The tarball has the same layout as the packages - `<top>/usr/...` - because
# that is what dpkg and rpm install. It is *not* a prefix layout: `usr/bin` is
# `/usr/bin` on the target, not `<prefix>/usr/bin`. This script copies the
# payload to `/` by default, the way `tar -C / -xzf` would, and `--prefix`
# re-roots the whole tree for a test install. `--bindir` et al. are not offered,
# because the shipped systemd unit names `/usr/bin/infinity` and
# `/usr/etc/infinity_conf.toml` as literals - moving one file without the unit
# would produce a service that cannot start.
#
#   sudo ./install.sh                 # into /
#   sudo ./install.sh --prefix /tmp/t # into /tmp/t/usr/bin, for a dry run
#   sudo ./install.sh --uninstall
#
# The dictionary tree is *not* in the tarball: it is ~250 MB and a host only
# needs the languages it indexes. Point the engine at a copy with
# INFINITY_RESOURCE_PATH, or install one under /usr/share/infinity/resource.

set -euo pipefail

C_RED='\033[0;31m'
C_GREEN='\033[0;32m'
C_RESET='\033[0m'

die() { echo -e "${C_RED}Error: $1${C_RESET}" >&2; exit 1; }
ok()  { echo -e "${C_GREEN}✓ $1${C_RESET}"; }

ROOT=""
UNINSTALL=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)     ROOT="${2:-}"; shift 2 ;;
        --prefix=*)   ROOT="${1#*=}"; shift ;;
        --uninstall)  UNINSTALL=1; shift ;;
        -h|--help)
            sed -n '3,24p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done
# `--prefix /` and no --prefix mean the same thing; strip a trailing slash so
# the joined paths do not become `//usr/bin`.
ROOT="${ROOT%/}"

# The payload sits beside this script, so the tarball can be unpacked anywhere:
# the layout is <top>/usr/..., and this file is at <top>/.
TOP="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ -d "$TOP/usr" ]] || die "no usr/ beside this script; unpack the whole tarball"

# Every path this installs, listed once so --uninstall removes exactly what was
# added and nothing else. Paths are relative to $TOP and keep their leading
# `usr/`: that prefix is part of the destination (`usr/bin` is /usr/bin), and
# stripping it was how an earlier version installed into /bin.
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
        [[ "$rel" == "$CONFIG_REL" ]] && continue
        rm -f "$ROOT/$rel"
    done
    # Reverse order: a directory is only removed once it is empty, and `|| true`
    # because one that another package also owns must stay.
    for (( i=${#DIRS[@]}-1; i>=0; i-- )); do
        [[ -n "${DIRS[i]}" && "${DIRS[i]}" != "." ]] || continue
        rmdir "$ROOT/${DIRS[i]}" 2>/dev/null || true
    done
    ok "removed the Infinity files under ${ROOT:-/}"
    exit 0
fi

for rel in "${FILES[@]}"; do
    dest="$ROOT/$rel"
    # Keep an operator's edited config across an upgrade; a fresh install still
    # writes the packaged default.
    if [[ "$rel" == "$CONFIG_REL" && -e "$dest" ]]; then
        ok "kept the existing $rel"
        continue
    fi
    mkdir -p "$(dirname "$dest")"
    # Preserve the mode from the tarball: the engine must stay executable and
    # the config 0644. `install` also replaces an existing file cleanly, which
    # matters on an upgrade where the old binary may still be running.
    mode="$(stat -c '%a' "$TOP/$rel" 2>/dev/null || stat -f '%Lp' "$TOP/$rel")"
    install -m "$mode" "$TOP/$rel" "$dest"
done

ok "installed $(printf '%s\n' "${FILES[@]}" | wc -l | tr -d ' ') files under ${ROOT:-/}"
echo
echo "The engine reads its dictionaries from /usr/share/infinity/resource."
echo "If they live elsewhere, export INFINITY_RESOURCE_PATH before starting it, or"
echo "copy a resource tree to /usr/share/infinity/resource."
