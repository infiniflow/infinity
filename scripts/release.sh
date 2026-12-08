#!/usr/bin/bash

# Publish a release onto github, docker hub and pypi.
#
# The engine shipped here is the Rust rewrite (`rust_engine/`), not the C++
# implementation in `src/`. Every package therefore comes from `cargo build
# --release`, and the artifacts are assembled by this script rather than by
# CPack: there is no CMake project to hand the packaging to any more.
#
# Two kinds of package are produced, for two audiences:
#
#   runtime   `infinity` — the server binary, its systemd unit and its config.
#             Installed by an operator onto a host that runs the database.
#
#   dev       `infinity-dev` — the libraries and headers a host process links:
#             the embedded engine (`libinfinity_embedded.{a,so}`) and the text
#             analyzer (`librag_analyzer.{a,so}`), with their C headers. This is
#             what a Go/cgo build such as RAGFlow consumes.
#
# Each kind is built twice, at two version numbers:
#
#   dev version   `<major>.<minor>.<patch+1>~dev.<YYYYMMDD>` — a nightly. Debian
#                 and RPM both sort `~` below the release, so an installed
#                 nightly is upgraded by the matching release, and a nightly
#                 never shadows it. GitHub gets a prerelease.
#
#   release ver.  the tag itself (`v0.7.5` -> `0.7.5`), from a tag that starts
#                 with `v`. GitHub gets a normal release.
#
# Platforms:
#
#   linux  x86-64-v3, arm64          deb, rpm, tar.gz
#   macos  arm64, x86_64              tar.gz
#
# macOS has no deb/rpm equivalent that a user installs by double-clicking, and
# signing/notarising a .pkg needs an Apple Developer certificate this script
# does not have. A tar.gz with the same bin/ + etc/ layout is what replaces it;
# `scripts/install.sh` inside the tarball installs it to /usr/local.
#
# You need prepare following before execute this script:
# - http/https proxy to speedup `docker push`
# - MY_GH_TOKEN (the github token shall be granted the admin permission)
# - DOCKERHUB_TOKEN (the hub.docker.com token shall be granted the read/write/delete permission)
# - PYPI_API_TOKEN (the pypi api token)
# - cargo, and the toolchain `rust_engine/rust-toolchain.toml` pins
# - both dpkg-deb and rpmbuild on Linux: every run produces .deb and .rpm, so a
#   host without one fails rather than publishing half a release
#
# The binary is built on this host, so the glibc it requires is this host's
# glibc. The documented floor is glibc 2.39 (Ubuntu 24.04); building on a newer
# host raises the floor and packaging warns when it does.
#
# Required CLI argument:
# - RELEASE_TAG
#
# Optional environment:
# - DIST_ONLY=1        build and package into dist/, publish nothing
# - SKIP_DOCKER=1      do not build or push the Docker image
# - SKIP_SDK=1         do not build or publish the Python SDK

set -euo pipefail
set -x

# Validate command line arguments
if [[ $# -ne 1 ]]; then
    echo "Error: Invalid number of arguments"
    echo "Usage: $0 <RELEASE_TAG>"
    echo ""
    echo "RELEASE_TAG must start with a letter and contain only letters, digits, dots, underscores, and hyphens."
    echo "Examples: v0.7.0, 0.7.0-dev1, test-0.7.0"
    exit 1
fi

RELEASE_TAG=$1

# Validate RELEASE_TAG format: must start with a letter and contain only alphanumeric, dot, underscore, hyphen
if [[ ! "$RELEASE_TAG" =~ ^[a-zA-Z][a-zA-Z0-9._-]*$ ]]; then
    echo "Error: Invalid RELEASE_TAG format: '$RELEASE_TAG'"
    echo ""
    echo "RELEASE_TAG must:"
    echo "  - Start with a letter (a-z or A-Z)"
    echo "  - Contain only letters, digits, dots (.), underscores (_), and hyphens (-)"
    echo ""
    echo "Examples: v0.7.0, 0.7.0-dev1, test-0.7.0"
    exit 1
fi
if [[ "$RELEASE_TAG" =~ ^v ]]; then
    PRERELEASE=false
else
    PRERELEASE=true
fi
GITHUB_SHA=$(git rev-parse HEAD)
REMOTE_NAME=$(git remote -v | awk '/github\.com[/:]infiniflow\/infinity/ && $3 == "(fetch)" {print $1; exit}')
RELEASE_DATETIME=$(date --rfc-3339=seconds)
WORKSPACE="$(git rev-parse --show-toplevel)"
RUST_DIR="$WORKSPACE/rust_engine"
DIST_DIR="$WORKSPACE/dist"

DIST_ONLY=${DIST_ONLY:-}
SKIP_DOCKER=${SKIP_DOCKER:-}
SKIP_SDK=${SKIP_SDK:-}
# Set by CI: the workflow is already running on the tag, and a shallow clone has
# neither the history nor the permission to move it. Retagging from a runner
# would also race the arch jobs against each other.
SKIP_RETAG=${SKIP_RETAG:-}

C_BOLD='\033[1m'
C_RED='\033[0;31m'
C_GREEN='\033[0;32m'
C_YELLOW='\033[1;33m'
C_RESET='\033[0m'

section() { echo -e "\n${C_BOLD}>>> $1${C_RESET}"; }
ok()      { echo -e "${C_GREEN}✓ $1${C_RESET}"; }
warn()    { echo -e "${C_YELLOW}! $1${C_RESET}"; }
die()     { echo -e "${C_RED}Error: $1${C_RESET}" >&2; exit 1; }

function git_retag() {
    if [[ "$RELEASE_TAG" =~ ^v ]]; then
        # For official releases (tags starting with 'v'), check if current commit has the tag
        CURRENT_TAGS=$(git tag --points-at HEAD)
        if echo "$CURRENT_TAGS" | grep -qx "$RELEASE_TAG"; then
            echo "Current commit already has tag $RELEASE_TAG, skipping retag."
            return
        else
            echo "Error: Current commit does not have tag $RELEASE_TAG"
            if [[ -n "$CURRENT_TAGS" ]]; then
                echo "Current commit has these tags: $CURRENT_TAGS"
            else
                echo "Current commit has no tags"
            fi
            echo "Please checkout the correct commit or tag before running this script."
            exit 1
        fi
    else
        # For prereleases, allow retagging
        git push $REMOTE_NAME :refs/tags/$RELEASE_TAG
        git tag -f $RELEASE_TAG HEAD
        git push -f $REMOTE_NAME $RELEASE_TAG:refs/tags/$RELEASE_TAG
    fi
}

# ---------------------------------------------------------------------------
# Versions
# ---------------------------------------------------------------------------
# The release version is the tag without its leading `v`; the nightly keeps the
# C++ pipeline's scheme (`<next patch>~nightly.<date>` -> here `~dev.<date>`) so
# an operator's existing update policy still sorts it below the release.
#
# Both are parsed out of the same tag so a `v0.7.5` run and a nightly run of the
# same commit describe the same code.
function version_fields() {
    local raw="${RELEASE_TAG#v}"
    # MAJOR.MINOR.PATCH from the leading numeric part; anything else is carried
    # as the prerelease suffix (e.g. 0.7.0-dev1 -> 0.7.0 + dev1).
    if [[ ! "$raw" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(.*)$ ]]; then
        die "RELEASE_TAG '$RELEASE_TAG' has no MAJOR.MINOR.PATCH prefix"
    fi
    V_MAJOR="${BASH_REMATCH[1]}"
    V_MINOR="${BASH_REMATCH[2]}"
    V_PATCH="${BASH_REMATCH[3]}"
    local rest="${BASH_REMATCH[4]}"
    if [[ -n "$rest" ]]; then
        rest="${rest#[-._]}"
        RAW_SUFFIX="${rest//[^a-zA-Z0-9.]/.}"
    else
        RAW_SUFFIX=""
    fi
}

function set_versions() {
    version_fields
    if [[ -n "$RAW_SUFFIX" ]]; then
        # A tag that already carries a suffix (0.7.0-dev1) is a prerelease of
        # its own; publishing another nightly version beside it would give the
        # same commit two names.
        RELEASE_VERSION="${V_MAJOR}.${V_MINOR}.${V_PATCH}~${RAW_SUFFIX}"
    else
        RELEASE_VERSION="${V_MAJOR}.${V_MINOR}.${V_PATCH}"
    fi
    DEV_DATE=$(date -u +%Y%m%d)
    DEV_VERSION="${V_MAJOR}.${V_MINOR}.$((V_PATCH + 1))~dev.${DEV_DATE}"
}

# ---------------------------------------------------------------------------
# Host detection
# ---------------------------------------------------------------------------
# Only the host's own architecture is packaged by default: a release job runs
# one matrix entry per runner, and cross-packaging an archive this script does
# not build would produce a package whose binary is the wrong machine code.
function detect_host() {
    case "$(uname -s)" in
        Linux)  HOST_OS=linux ;;
        Darwin) HOST_OS=darwin ;;
        *)      die "unsupported host: $(uname -s)" ;;
    esac
    case "$(uname -m)" in
        x86_64|amd64)   HOST_ARCH=amd64 ;;
        arm64|aarch64)  HOST_ARCH=arm64 ;;
        *)              die "unsupported host arch: $(uname -m)" ;;
    esac
    # Package naming follows the C++ pipeline, so the C++ release's asset names
    # and these stay recognisable to the same operator.
    #
    # Only the x86-64-v3 baseline ships. It is the AVX2 level (Haswell, 2013)
    # and the one the Rust workspace's SIMD kernels are compiled against; v2
    # gives up the 256-bit registers they rely on, and v4 excludes every CPU
    # older than Sapphire Rapids. macOS has no such levels and gets plain
    # `arm64` / `x86_64`.
    case "$HOST_OS/$HOST_ARCH" in
        linux/amd64)
            # The level is in the artifact, put there by
            # `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS`; this only names
            # it, and refuses anything else so a mis-set variable cannot label a
            # v3 binary as something else.
            case "${RUST_TARGET_CPU:-x86-64-v3}" in
                x86-64-v3) PACKAGE_ARCH=x86_64-v3 ;;
                *) die "RUST_TARGET_CPU must be x86-64-v3, got '${RUST_TARGET_CPU}'" ;;
            esac
            ;;
        linux/arm64)  PACKAGE_ARCH=aarch64 ;;
        darwin/arm64) PACKAGE_ARCH=arm64 ;;
        darwin/amd64) PACKAGE_ARCH=x86_64 ;;
    esac
    # Debian and RPM spell the architecture differently from the file name.
    case "$PACKAGE_ARCH" in
        x86_64-v*) DEB_ARCH=amd64;  RPM_ARCH=x86_64 ;;
        aarch64)   DEB_ARCH=arm64;  RPM_ARCH=aarch64 ;;
    esac
    ok "host: ${HOST_OS}/${HOST_ARCH}, package arch ${PACKAGE_ARCH}"
}

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------
# The engine binary must not depend on libstdc++.so.6.
#
# It has to be linked at all only because RocksDB is C++: `librocksdb-sys`
# emits `cargo:rustc-link-lib=dylib=stdc++` for a Linux target, and the linker
# resolves that to the shared library. Leaving it shared means the package
# needs whatever libstdc++ the host happens to have, and a host whose C++
# runtime is older than the toolchain that built the binary fails at start with
# a GLIBCXX version error - a failure the package manager cannot prevent,
# because the version is in the symbol, not in the package version.
#
# `CXXSTDLIB` (the variable rocksdb checks first) does not help: it is
# substituted into `rustc-link-lib`, whose value must be a bare library name,
# so a path to the `.a` is rejected by rustc and an empty value removes the
# link entirely ("undefined reference to std::__cxx11::basic_string"). Writing
# `-static-libstdc++` into RUSTFLAGS does not help either: cargo appends the
# target's rustflags *before* the `-lstdc++` that `librocksdb-sys` contributes,
# so the flag's scope has already ended by the time that library is named.
#
# What does work is the linker driver's own `-static-libstdc++`, applied where
# it takes effect. `cc` in the version this project builds with has no such
# flag, so the substitution is done by a wrapper: `-lstdc++` is replaced with
# the absolute path of the static archive that ships with the same toolchain.
# The archive is found rather than hard-coded, so this does not tie the build
# to one distribution's layout.
#
# Result, measured on this tree: 57 MB -> 58 MB and no `libstdc++.so.6` in
# `ldd`. The version requirement the package declares shrinks to glibc alone.
#
# The archive is looked up rather than hard-coded:
# `gcc -print-file-name=libstdc++.a` is the toolchain's own answer and is
# preferred, because a `find` over /usr/lib* can return a different GCC major
# version than the one compiling - and linking another ABI's symbols is worse
# than a dynamic dependency. The `find` is the fallback for a host whose driver
# does not know the name.
#
# `|| true` is load-bearing under `set -o pipefail`: `head -1` closes the pipe,
# `find` dies of SIGPIPE with 141, and the pipeline status becomes that 141 -
# which `set -e` turns into an aborted release. That is what silently ended a
# packaging run before this was written down.
function static_libstdcpp() {
    local cc_bin="${CC:-cc}" printed
    printed=$("$cc_bin" -print-file-name=libstdc++.a 2>/dev/null || true)
    if [[ -n "$printed" && -f "$printed" && "$printed" = /* ]]; then
        printf '%s\n' "$printed"
        return 0
    fi
    local found
    found=$(find "$(dirname "$(command -v "$cc_bin")")/.." \
                  /usr/lib/gcc /usr/lib64/gcc /usr/lib /usr/lib64 \
                  -name 'libstdc++.a' 2>/dev/null | head -1 || true)
    [[ -n "$found" && -f "$found" ]] || return 1
    printf '%s\n' "$found"
}

function libstdcpp_static_linker() {
    local cc_bin static_ar wrapper
    cc_bin="${CC:-cc}"
    if ! static_ar="$(static_libstdcpp)"; then
        warn "no static libstdc++.a found; the binary will need libstdc++.so.6"
        return 1
    fi
    wrapper="$(mktemp -d)/link-with-static-libstdc++.sh"
    cat > "$wrapper" <<WRAP
#!/usr/bin/bash
# Rewrite the one dynamic C++ runtime reference into a static link, then hand
# the whole command line to the real driver. Only the library *reference* is
# changed: every other flag, object and search path is passed through as-is.
args=()
for arg in "\$@"; do
    case "\$arg" in
        -lstdc++|-l:libstdc++.so) args+=("${static_ar}") ;;
        *) args+=("\$arg") ;;
    esac
done
exec "${cc_bin}" "\${args[@]}"
WRAP
    chmod +x "$wrapper"
    printf '%s\n' "$wrapper"
}

function build_rust() {
    section "Building the Rust engine (${PACKAGE_ARCH})"
    local linker=""
    if [[ "$HOST_OS" == linux ]]; then
        linker="$(libstdcpp_static_linker || true)"
    fi
    local -a envs=()
    if [[ -n "$linker" ]]; then
        envs+=("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=$linker")
        envs+=("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$linker")
        ok "static libstdc++: no libstdc++.so.6 dependency"
    fi
    # Pin the instruction set here too, not only in the workflow: a manual run
    # otherwise falls back to `.cargo/config.toml`'s `target-cpu=native` while
    # the package is still named `x86_64-v3`, so it can fault on an older CPU.
    # The values match `.github/workflows/release.yml`.
    if [[ "$HOST_OS" == linux ]]; then
        case "$HOST_ARCH" in
            amd64)
                envs+=("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C target-cpu=x86-64-v3")
                # RocksDB's C side; `-mpclmul` because no x86-64-vN level defines
                # `__PCLMUL__` and `crc32c.cc` needs it.
                envs+=("CFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v3 -mpclmul")
                envs+=("CXXFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v3 -mpclmul")
                ;;
            arm64)
                envs+=("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C target-cpu=neoverse-n2")
                envs+=("CFLAGS_aarch64_unknown_linux_gnu=-mcpu=neoverse-n2")
                envs+=("CXXFLAGS_aarch64_unknown_linux_gnu=-mcpu=neoverse-n2")
                ;;
        esac
    fi
    # `RUSTC_WRAPPER` is cleared so a sccache binary that is not installed does
    # not fail the build; the release job installs the pinned toolchain itself.
    ( cd "$RUST_DIR" \
        && env "${envs[@]}" RUSTC_WRAPPER="${RUSTC_WRAPPER:-}" \
             cargo build --release -p cli -p embedded-ffi -p analyzer-ffi )
    local exe="$RUST_DIR/target/release/infinity"
    [[ -x "$exe" ]] || die "cargo produced no binary at $exe"
    file "$exe" | grep -Eq 'ELF|Mach-O' || die "$exe is not a native binary"
    if [[ "$HOST_OS" == linux ]]; then
        # The point of the wrapper: assert it rather than trust it. A tree that
        # reverts to a shared C++ runtime should fail the release, not ship.
        if ldd "$exe" 2>/dev/null | grep -q 'libstdc++'; then
            die "$exe still depends on libstdc++.so.6 (linker wrapper did not take effect)"
        fi
    fi
    ok "engine binary: $(du -h "$exe" | cut -f1)"
}

# ---------------------------------------------------------------------------
# Payload assembly
# ---------------------------------------------------------------------------
# One staging tree per package, built from scratch each time: a package that
# inherited a file from the previous run is the kind of defect nobody notices
# until an operator finds a stale unit file on the host.

# The resource tree. It is ~250 MB and lives in the `resource` submodule, so a
# checkout that never initialised it cannot produce a working runtime package.
# The dev package does not carry it: a host that links the analyzer points it at
# its own copy (RAGFLOW_DICT_PATH, /usr/share/infinity/resource).
function require_resource() {
    local dir="$WORKSPACE/resource"
    [[ -f "$dir/rag/huqie.trie" ]] || die "resource/ is empty; run 'git submodule update --init resource'"
    printf '%s\n' "$dir"
}

# stage_runtime <tree> <version>
#
# The layout mirrors what CPack produced, so the paths in the shipped systemd
# unit (`/usr/bin/infinity`, `/usr/etc/infinity_conf.toml`) and in
# `conf/postinst` stay correct.
function stage_runtime() {
    local tree="$1" version="$2"
    rm -rf "$tree"
    mkdir -p "$tree/usr/bin" "$tree/usr/etc" "$tree/usr/lib/systemd/system"

    install -m 0755 "$RUST_DIR/target/release/infinity" "$tree/usr/bin/infinity"
    install -m 0644 "$WORKSPACE/conf/infinity.service" "$tree/usr/lib/systemd/system/infinity.service"
    install -m 0644 "$WORKSPACE/conf/infinity_conf.toml" "$tree/usr/etc/infinity_conf.toml"

    # The config's `general.version` is checked against the build at startup
    # (`Config::validate` restores the build's value and logs a warning). Rewrite
    # it so an installed package reports the version it was built as.
    sed -i.bak -E "s/^version([[:space:]]*)=.*/version                  = \"${version}\"/" \
        "$tree/usr/etc/infinity_conf.toml"
    rm -f "$tree/usr/etc/infinity_conf.toml.bak"
    grep -q "= \"${version}\"" "$tree/usr/etc/infinity_conf.toml" \
        || die "could not set general.version in infinity_conf.toml"
}

# stage_dev <tree> <version>
#
# Static archives only. Both libraries are linked into the host's binary, and a
# Go/cgo build (`-extldflags` aside) cannot use a shared object anyway: cgo
# names the archive in #cgo LDFLAGS and links it in. Shipping one link form also
# removes the question of which one a consumer picked when a bug is reported.
function stage_dev() {
    local tree="$1" version="$2"
    rm -rf "$tree"
    mkdir -p "$tree/usr/lib/pkgconfig" "$tree/usr/include/infinity"

    local rel="$RUST_DIR/target/release"
    local f
    for f in libinfinity_embedded.a librag_analyzer.a; do
        [[ -f "$rel/$f" ]] || die "missing $rel/$f"
        install -m 0644 "$rel/$f" "$tree/usr/lib/$f"
    done

    install -m 0644 "$RUST_DIR/crates/embedded-ffi/include/infinity_embedded.h" \
        "$tree/usr/include/infinity/infinity_embedded.h"
    install -m 0644 "$RUST_DIR/crates/analyzer-ffi/include/rag_analyzer_c_api.h" \
        "$tree/usr/include/infinity/rag_analyzer_c_api.h"

    # A pkg-config file per library, naming the archive by path rather than with
    # `-l`: that is what makes the link static regardless of what else is on the
    # consumer's search path.
    #
    # RocksDB's objects in `libinfinity_embedded.a` need the C++ runtime
    # (`std::__cxx11::basic_string`), and a bare `-lstdc++` would resolve that to
    # the consumer's shared copy - the very dependency these packages exist to
    # avoid. `-Wl,-Bstatic -lstdc++ -Wl,-Bdynamic` asks the linker for the static
    # archive and then restores the default, so the flags stay valid on any
    # distribution; an absolute path to this host's `libstdc++.a` (what this used
    # to write) names a file that only exists on the machine that built the
    # package.
    #
    # `librag_analyzer.a` needs no C++ runtime: its only undefined C++ symbol is
    # a weak `__cxa_thread_atexit_impl`, which glibc itself provides.
    cat > "$tree/usr/lib/pkgconfig/infinity-embedded.pc" <<EOF
prefix=/usr
exec_prefix=\${prefix}
libdir=\${prefix}/lib
includedir=\${prefix}/include/infinity

Name: infinity-embedded
Description: The embedded Infinity document engine (Rust, static)
Version: ${version}
Libs: \${libdir}/libinfinity_embedded.a -Wl,-Bstatic -lstdc++ -Wl,-Bdynamic -lm -lpthread -ldl
Cflags: -I\${includedir}
EOF
    cat > "$tree/usr/lib/pkgconfig/infinity-analyzer.pc" <<EOF
prefix=/usr
exec_prefix=\${prefix}
libdir=\${prefix}/lib
includedir=\${prefix}/include/infinity

Name: infinity-analyzer
Description: The Infinity text analyzers (Rust, static)
Version: ${version}
Libs: \${libdir}/librag_analyzer.a -lm -lpthread
Cflags: -I\${includedir}
EOF
    # A host without pkg-config reads this instead of guessing the flags.
    mkdir -p "$tree/usr/share/doc/infinity-dev"
    cat > "$tree/usr/share/doc/infinity-dev/LINKING" <<'EOF'
Both libraries are static archives. Link either one into your binary:

  cc app.c $(pkg-config --cflags --libs infinity-embedded)
  cc app.c $(pkg-config --cflags --libs infinity-analyzer)

or without pkg-config:

  cc app.c -I/usr/include/infinity /usr/lib/libinfinity_embedded.a \
     -Wl,-Bstatic -lstdc++ -Wl,-Bdynamic -lm -lpthread -ldl

  cc app.c -I/usr/include/infinity /usr/lib/librag_analyzer.a \
     -lm -lpthread

The embedded engine needs the C++ runtime because it contains RocksDB; naming
`-lstdc++` without `-Wl,-Bstatic` would make your binary depend on the shared
libstdc++ the packages are built to avoid. The analyzer needs no C++ runtime.

The analyzer reads its dictionaries from /usr/share/infinity/resource, or from
INFINITY_RESOURCE_PATH when that is set.
EOF
}

# stage_tarball <tree> <name> <top>
#
# The C++ tarball had a single top-level directory (`infinity-x86_64-v3/`) so
# an operator could unpack it anywhere without scattering files. Keep that.
function stage_tarball() {
    local tree="$1" name="$2" top="$3" out="$4"
    local work
    work="$(mktemp -d)"
    cp -a "$tree" "$work/$top"
    # The installer goes at the top of the tarball, beside usr/: macOS has no
    # package manager step and a Linux host that unpacks prefers one command
    # over a list of cp's. It is not part of the packages - dpkg/rpm install the
    # same files to the same places already.
    install -m 0755 "$WORKSPACE/scripts/install.sh" "$work/$top/install.sh"
    tar --owner=root --group=root --numeric-owner -C "$work" -czf "$out" "$top"
    rm -rf "$work"
}

# The glibc and libstdc++ symbols the binary actually needs, read from its
# symbol versions rather than declared by hand: a hard-coded `libc6 (>= 2.34)`
# installs on a host whose glibc is older than the toolchain that built it, and
# the failure then shows up as a loader error at first start instead of as a
# dependency the package manager refuses.
#
# Linux only: `objdump` is what reads the version section, and the macOS job
# ships a tarball with no package metadata to fill in.
function binary_requirements() {
    [[ "$HOST_OS" == linux ]] || { printf '\n'; return 0; }
    command -v objdump >/dev/null || { printf '\n'; return 0; }
    local exe="$RUST_DIR/target/release/infinity"
    # `sort -uV` is GNU; BSD sort has no -V, and macOS is the only host that
    # lacks objdump, so this branch never runs there. The redirect keeps a
    # toolchain without version sections from aborting the build under
    # `pipefail`.
    local glibc glibcxx
    glibc=$(objdump -T "$exe" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1 || true)
    glibcxx=$(objdump -T "$exe" 2>/dev/null | grep -o 'GLIBCXX_[0-9.]*' | sed 's/GLIBCXX_//' | sort -uV | tail -1 || true)
    # A binary linked against the static C++ runtime imports no C++ symbol, so
    # glibcxx is empty. That is the intended state, not a failed measurement:
    # `build_rust` has already asserted the shared library is gone.
    printf '%s %s\n' "${glibc}" "${glibcxx}"
}

# ---------------------------------------------------------------------------
# Packages
# ---------------------------------------------------------------------------
# dpkg-deb and rpmbuild are used directly rather than CPack: there is no CMake
# project left to drive them, and the control/metadata below is short enough to
# read.
#
# Both are required on Linux, and the message names the package to install on
# either kind of host: the release runs on hosts of both families (openSUSE for
# rpmbuild, Debian/Ubuntu for dpkg-deb) and neither ships the other's tool.
function require_package_tools() {
    local missing=""
    command -v dpkg-deb >/dev/null || missing+=" dpkg-deb"
    command -v rpmbuild >/dev/null || missing+=" rpmbuild"
    [[ -z "$missing" ]] && return 0
    die "missing:${missing}. Install them before packaging: 'zypper install dpkg rpm-build' (openSUSE) or 'apt-get install dpkg-dev rpm' (Debian/Ubuntu). Both formats ship from every run; producing one silently would publish a release missing half its assets."
}

# deb <tree> <version> <package-name> <arch> <depends> <description> <out>
function deb() {
    local tree="$1" version="$2" name="$3" arch="$4" depends="$5" desc="$6" out="$7"
    local root
    root="$(mktemp -d)"
    # `mktemp -d` makes the directory 0700, and that mode becomes the mode of
    # the package's `./` entry. dpkg extracts into /, so it does not chmod the
    # real root, but a 0700 `./` in `dpkg-deb -c` looks like a defect and some
    # tools apply it.
    chmod 0755 "$root"
    mkdir -p "$root/DEBIAN"
    cp -a "$tree/usr" "$root/usr"

    # A `~` in the version is legal in Debian and sorts below the release, which
    # is what makes a nightly upgradeable and non-shadowing.
    local size
    size=$(du -sk "$root/usr" | cut -f1)
    cat > "$root/DEBIAN/control" <<EOF
Package: ${name}
Version: ${version}
Section: database
Priority: optional
Architecture: ${arch}
Depends: ${depends}
Installed-Size: ${size}
Maintainer: Zhichang Yu <yuzhichang@gmail.com>
Description: ${desc}
 The AI-native database built for LLM applications, offering incredibly
 fast vector and full-text search.
EOF

    # The server package creates the service account and its directories on
    # install; the dev package has nothing to set up, so it ships no script.
    if [[ "$name" == "infinity" ]]; then
        install -m 0755 "$WORKSPACE/conf/postinst" "$root/DEBIAN/postinst"
        cat > "$root/DEBIAN/prerm" <<'PRERM'
#!/usr/bin/bash
# On an upgrade, stop the unit so the old binary is not running while the new
# one replaces it, and record that it was up so `postinst` can restart it. A
# fresh install or a removal leaves no marker.
if [ "$1" = "upgrade" ] && systemctl is-active --quiet infinity; then
    systemctl stop infinity 2>/dev/null || true
    : > /run/infinity.was-active
fi
PRERM
        chmod 0755 "$root/DEBIAN/prerm"
    fi

    dpkg-deb --root-owner-group --build "$root" "$out" >/dev/null
    rm -rf "$root"
}

# rpm <tree> <version> <package-name> <arch> <requires> <summary> <out>
function rpm() {
    local tree="$1" version="$2" name="$3" arch="$4" requires="$5" summary="$6" out="$7"
    local top
    top="$(mktemp -d)"
    mkdir -p "$top/SPECS"

    # Built as text rather than with a here-doc full of command substitutions:
    # `$( [[ ... ]] && ... )` under `set -e` turns "the condition is false" into
    # an aborted script, and the condition here is false for one of the two
    # packages.
    local requires_line="" files_block post_block="" preun_block=""
    if [[ -n "$requires" ]]; then
        requires_line="Requires:       ${requires}"
    fi
    if [[ "$name" == "infinity" ]]; then
        files_block=$'/usr/bin/infinity\n/usr/lib/systemd/system/infinity.service\n/usr/etc/infinity_conf.toml'
        # Assembled from quoted pieces: inside a double-quoted string a backtick
        # or `$(...)` in the text would be executed, and a comment mentioning
        # `|| true` was enough to break the spec. `sed` indents the install
        # script so it reads as part of the spec rather than as a stray block at
        # column zero.
        post_block=$'%post\n'
        post_block+="$(sed 's/^/ /' "$WORKSPACE/conf/postinst")"$'\n'
        post_block+=$'\n%preun\n'
        post_block+=$'# On an upgrade ($1 == 1), record that the unit was running and stop it;\n'
        post_block+=$'# `%post` restarts it. A fresh install or an erase leaves no marker.\n'
        post_block+=$'if [ "$1" = "1" ] && systemctl is-active --quiet infinity; then\n'
        post_block+=$'    systemctl stop infinity 2>/dev/null || true\n'
        post_block+=$'    : > /run/infinity.was-active\n'
        post_block+=$'fi\n'
    else
        files_block=$'/usr/lib/libinfinity_embedded.a\n/usr/lib/librag_analyzer.a\n/usr/include/infinity\n/usr/lib/pkgconfig\n/usr/share/doc/infinity-dev'
    fi

    # RPM keeps the tilde below the release here too, but only in the Version
    # field, which is why the whole version string is used unmodified.
    cat > "$top/SPECS/${name}.spec" <<EOF
Name:           ${name}
Version:        ${version}
Release:        1
Summary:        ${summary}
License:        Apache-2.0
Vendor:         infiniflow
AutoReqProv:    no
BuildArch:      ${arch}
${requires_line}

%description
The AI-native database built for LLM applications, offering incredibly fast
vector and full-text search.

%prep
%build
%install
rm -rf %{buildroot}
mkdir -p %{buildroot}
cp -a ${tree}/usr %{buildroot}/usr

%files
${files_block}

${post_block}
EOF

    rpmbuild -bb --define "_topdir $top" \
        --define "_rpmdir $top/RPMS" --define "_build_id_links none" \
        "$top/SPECS/${name}.spec" >/dev/null
    local built
    # `head -1` makes `find` die of SIGPIPE, which `pipefail` would turn into a
    # failed build even though the package exists.
    built=$(find "$top" -name "${name}-${version}-1*.rpm" | head -1 || true)
    [[ -n "$built" ]] || die "rpmbuild produced no package for $name"
    mv "$built" "$out"
    rm -rf "$top"
}

# ---------------------------------------------------------------------------
# Package set
# ---------------------------------------------------------------------------
# Four runtime packages and four dev packages, for the two version numbers.
# The staging trees are reused between the two versions, which is safe because
# nothing in them depends on the version except the config's `general.version`;
# stage_runtime rewrites it on every call.
function make_packages() {
    section "Assembling packages for ${PACKAGE_ARCH}"
    DIST_DIR="$DIST_DIR" mkdir -p "$DIST_DIR"
    local rt_tree dv_tree
    rt_tree="$(mktemp -d)"
    dv_tree="$(mktemp -d)"
    local prefix="infinity-${PACKAGE_ARCH}"
    local dev_prefix="infinity-dev-${PACKAGE_ARCH}"

    # Read once, from the binary every package ships.
    local reqs="" glibc_ver="" glibcxx_ver=""
    reqs="$(binary_requirements)"
    if [[ -n "$reqs" ]]; then
        glibc_ver="${reqs%% *}"
        glibcxx_ver="${reqs##* }"
    fi
    if [[ -n "$glibc_ver" ]]; then
        if [[ -n "$glibcxx_ver" ]]; then
            ok "binary needs glibc >= ${glibc_ver}, libstdc++.so.6(GLIBCXX_${glibcxx_ver})"
        else
            ok "binary needs glibc >= ${glibc_ver} only (C++ runtime is static)"
        fi
    elif [[ "$HOST_OS" == linux ]]; then
        warn "could not read the binary's symbol versions; the runtime package declares no libc floor"
    fi
    # Built on the host, the floor is whatever this host's libc is. The docs
    # promise glibc 2.39+ (Ubuntu 24.04), so a build on an older host is fine
    # and a build on a newer one quietly narrows who can install the packages.
    # Say it while packaging; a guard, not a variable, because the floor is a
    # property of the artifact and there is nothing to configure.
    local supported_glibc="2.39"
    if [[ -n "$glibc_ver" && "$glibc_ver" != "$supported_glibc" ]] \
       && [[ "$(printf '%s\n%s\n' "$supported_glibc" "$glibc_ver" | sort -V | tail -1)" == "$glibc_ver" ]]; then
        warn "binary needs glibc ${glibc_ver}, above the documented ${supported_glibc}+ floor:"
        warn "  these packages will not load on a host older than that (docs/getstarted/deploy_infinity_server.mdx)"
    fi

    # Two (kind, version) pairs: the nightly and the release.
    local versions=("dev:${DEV_VERSION}" "rel:${RELEASE_VERSION}")

    local kind ver
    for pair in "${versions[@]}"; do
        kind="${pair%%:*}"
        ver="${pair#*:}"

        stage_runtime "$rt_tree" "$ver"
        stage_dev "$dv_tree" "$ver"

        # tarball, for both platforms
        stage_tarball "$rt_tree" "$prefix" "$prefix" \
            "$DIST_DIR/${prefix}-${ver}.tar.gz"
        stage_tarball "$dv_tree" "$dev_prefix" "$dev_prefix" \
            "$DIST_DIR/${dev_prefix}-${ver}.tar.gz"

        if [[ "$HOST_OS" == linux ]]; then
            # Both packers are required. A host that had only one used to skip
            # the other with a warning, which published a release missing half
            # its assets - the failure shows up as a user's `apt install` that
            # cannot find the package, long after the run went green. Failing
            # here instead names the missing package while it is still cheap to
            # install (`dpkg` on an rpm host, `rpm-build` on a dpkg host).
            require_package_tools

            local deb_dep="systemd" rpm_dep="systemd"
            if [[ -n "$glibc_ver" ]]; then
                deb_dep="libc6 (>= ${glibc_ver}), ${deb_dep}"
                rpm_dep="glibc >= ${glibc_ver}, ${rpm_dep}"
            fi
            # The C++ runtime is static, so no package may require it. Declared
            # only if the binary still imports a GLIBCXX symbol, which would
            # mean the static link did not take effect - and `build_rust` has
            # already failed the run in that case. Kept as a guard rather than
            # deleted so the requirement cannot silently go missing if the
            # static link is ever reverted.
            if [[ -n "$glibcxx_ver" ]]; then
                warn "binary still imports GLIBCXX_${glibcxx_ver}; declaring the C++ runtime as a dependency"
                deb_dep="libstdc++6, ${deb_dep}"
                # RPM: the requirement must name the symbol, not the package
                # version. `libstdc++ >= 3.4.32` would compare 3.4.32 against
                # libstdc++6-16.2.1 and fail on every host; the generated
                # Provides are `libstdc++.so.6(GLIBCXX_3.4.32)(64bit)`.
                rpm_dep="libstdc++.so.6(GLIBCXX_${glibcxx_ver})(64bit), ${rpm_dep}"
            fi

            deb "$rt_tree" "$ver" infinity "$DEB_ARCH" "$deb_dep" \
                "Infinity: the AI-native database for LLM applications" \
                "$DIST_DIR/infinity-${PACKAGE_ARCH}-${ver}.deb"
            rpm "$rt_tree" "$ver" infinity "$RPM_ARCH" "$rpm_dep" \
                "Infinity: the AI-native database for LLM applications" \
                "$DIST_DIR/infinity-${PACKAGE_ARCH}-${ver}.rpm"

            # Dev: nothing is required at install time. The archives are
            # self-contained; a host that links one already has a C++ runtime,
            # and pinning a version here would refuse to install on a host whose
            # toolchain is older than the one that built the archive.
            deb "$dv_tree" "$ver" infinity-dev "$DEB_ARCH" "" \
                "Infinity development files: the embedded engine and the text analyzer" \
                "$DIST_DIR/${dev_prefix}-${ver}.deb"
            rpm "$dv_tree" "$ver" infinity-dev "$RPM_ARCH" "" \
                "Infinity development files: the embedded engine and the text analyzer" \
                "$DIST_DIR/${dev_prefix}-${ver}.rpm"
        fi
    done

    rm -rf "$rt_tree" "$dv_tree"

    # `nullglob` so a packer this host does not have leaves no `./*.deb` line in
    # the checksum file: a literal glob is not a checksum of anything.
    ( shopt -s nullglob
      cd "$DIST_DIR"
      files=(./*.tar.gz ./*.deb ./*.rpm)
      if [[ ${#files[@]} -gt 0 ]]; then
          sha256sum "${files[@]}" > SHA256SUMS
      fi )
    section "Packages"
    ls -lh "$DIST_DIR"
}

# ---------------------------------------------------------------------------
# Docker
# ---------------------------------------------------------------------------
# The image is the runtime tarball's payload plus a base image, which is why it
# no longer needs a CMake build directory as its build context.
function build_image() {
    section "Building the Docker image (${PACKAGE_ARCH})"
    # The Dockerfile is the checked-in one: a second copy inlined here is how
    # the image and the packages drift apart. It takes `resource/` and a file
    # named `infinity` from the build context, so the context is a directory
    # that holds exactly those two.
    local ctx
    ctx="$(mktemp -d)"
    cp -a "$WORKSPACE/resource" "$ctx/resource"
    install -D -m 0755 "$RUST_DIR/target/release/infinity" "$ctx/infinity"
    docker build \
        -t "infiniflow/infinity:${RELEASE_TAG}-${PACKAGE_ARCH}" \
        -f "$WORKSPACE/scripts/Dockerfile_infinity" "$ctx"
    rm -rf "$ctx"
}

function publish_image() {
    section "Publishing the Docker image"
    local local_tag="infiniflow/infinity:${RELEASE_TAG}-${PACKAGE_ARCH}"
    if [[ "$HOST_OS" == darwin ]]; then
        warn "Docker images are built and pushed by the Linux jobs only; skipping on macOS"
        return 0
    fi
    if [ -n "${DOCKER_REGISTRY:-}" ]; then
        echo "Pushing to custom registry: $DOCKER_REGISTRY"
        docker tag "$local_tag" "${DOCKER_REGISTRY}/infiniflow/infinity:${RELEASE_TAG}-${PACKAGE_ARCH}"
        docker push "${DOCKER_REGISTRY}/infiniflow/infinity:${RELEASE_TAG}-${PACKAGE_ARCH}"
    else
        echo "Pushing to Docker Hub"
        docker login --username infiniflow --password-stdin <<< $DOCKERHUB_TOKEN
        docker push "$local_tag"
    fi
}

# ---------------------------------------------------------------------------
# Publish
# ---------------------------------------------------------------------------
function publish_sdk() {
    if [[ -n "$SKIP_SDK" ]]; then
        warn "SKIP_SDK is set; not building the Python SDK"
        return 0
    fi
    if [[ "$PRERELEASE" == "false" ]]; then
        # Build from this checkout first: without it `uv publish` uploads
        # whatever wheel already sits in `dist/`, which may be another commit's.
        # Mirrors the `infinity-sdk` job in `.github/workflows/release.yml`.
        # The script runs with `set -x`, which would print the token as part
        # of the command. Inside the guarded section add `set +x` is not
        # enough (the shell echoes the `set +x` line either way), so pass the
        # secret through the environment `uv` reads instead of argv.
        set +x
        cd "$WORKSPACE"
        uv run --python 3.13 python/infinity_sdk/prepare_huqie.py
        uv build --python 3.13
        UV_PUBLISH_TOKEN="$PYPI_API_TOKEN" uv publish
        set -x
    else
        echo "Skipping twine upload because $RELEASE_TAG is a prerelease."
    fi
}

# The nightly assets and the release assets go to the same GitHub release, so a
# file name has to say which it is: `~dev.` does that, and both versions of a
# given arch are present for comparison.
function publish_github() {
    section "Publishing to GitHub"
    gh auth login --with-token <<< $MY_GH_TOKEN
    # One job per architecture runs this concurrently, so "does it exist?" is a
    # check-then-act race: two jobs can both see "no" and both call create, and
    # the loser exits non-zero. Treat create as best-effort and assert the
    # release exists afterwards, which is the only property this needs.
    if gh release view $RELEASE_TAG > /dev/null 2>&1; then
        echo "Release $RELEASE_TAG already exists. Skipping creation."
    else
        gh release create $RELEASE_TAG --prerelease=$PRERELEASE || true
    fi
    if ! gh release view $RELEASE_TAG > /dev/null 2>&1; then
        die "could not create release $RELEASE_TAG"
    fi
    gh release edit $RELEASE_TAG --notes "Release $RELEASE_TAG created from $GITHUB_SHA at $RELEASE_DATETIME" \
        --prerelease=$PRERELEASE

    # Upload assets (will overwrite existing ones with --clobber). Uploading
    # only this host's arch keeps the macOS and Linux jobs from fighting over
    # the same release: each adds its own files.
    local assets=()
    local f
    for f in "$DIST_DIR"/*.tar.gz "$DIST_DIR"/*.deb "$DIST_DIR"/*.rpm; do
        [[ -f "$f" ]] && assets+=("$f")
    done
    if [[ ${#assets[@]} -eq 0 ]]; then
        die "no package in $DIST_DIR to upload"
    fi
    gh release upload "$RELEASE_TAG" "${assets[@]}" --clobber
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
set_versions
detect_host

section "Release ${RELEASE_TAG}"
echo "  release version: ${RELEASE_VERSION}"
echo "  dev version:     ${DEV_VERSION}"
echo "  prerelease:      ${PRERELEASE}"

if [[ -n "$SKIP_RETAG" ]]; then
    warn "SKIP_RETAG is set; the tag is left as it is"
elif [[ -z "$DIST_ONLY" ]]; then
    git_retag
else
    warn "DIST_ONLY is set; not retagging or publishing"
fi

build_rust
make_packages

if [[ -n "$DIST_ONLY" ]]; then
    ok "dist/ is ready; nothing was published"
    exit 0
fi

if [[ -z "$SKIP_DOCKER" ]]; then
    build_image
    publish_image
else
    warn "SKIP_DOCKER is set; not building the Docker image"
fi

publish_sdk
publish_github
