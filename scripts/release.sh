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
#   runtime   `infinity` — the server binary, its systemd unit, config and dictionaries.
#             Installed by an operator onto a host that runs the database.
#
#   dev       `infinity-dev` — the embedded engine (`libinfinity_embedded.a`)
#             and text analyzer (`librag_analyzer.a`), with their C headers and
#             dictionaries. A Go/cgo build such as RAGFlow consumes these files.
#
# Each run produces one package version, based on the tag or the engine version.
#
#   dev version   `<major>.<minor>.<patch+1>~dev.<YYYYMMDD>` — a nightly. Debian
#                 and RPM both sort `~` below the release, so an installed
#                 nightly is upgraded by the matching release, and a nightly
#                 never shadows it. GitHub gets a prerelease.
#
#   release ver.  derived from the tag (`v0.7.5` -> `0.7.5`,
#                 `v0.7.6-dev2` -> `0.7.6~dev2`). A suffix marks a prerelease.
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
# - the dictionary submodule: `git submodule update --init resource`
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
#                     Official releases publish the wheel and sdist built in a fresh directory.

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
GITHUB_SHA=$(git rev-parse HEAD)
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
        # Versioned releases must already have their tag on the current commit.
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
        # The nightly tag follows the current commit.
        local remote_name
        remote_name=$(git remote -v | awk '$2 ~ /github\.com(\/|:)infiniflow\/infinity(\.git)?$/ && $3 == "(fetch)" && !found { print $1; found = 1 }')
        [[ -n "$remote_name" ]] || die "no Git remote for infiniflow/infinity"
        git tag -f "$RELEASE_TAG" HEAD
        git push -f "$remote_name" "$RELEASE_TAG:refs/tags/$RELEASE_TAG"
    fi
}

# ---------------------------------------------------------------------------
# Versions
# ---------------------------------------------------------------------------
# The release version is the tag without its leading `v`; the nightly keeps the
# C++ pipeline's scheme (`<next patch>~nightly.<date>` -> here `~dev.<date>`) so
# an operator's existing update policy still sorts it below the release.
#
# The mutable `nightly` tag takes its numeric base from the Rust binary's build
# version. Official tags already carry their own numeric version.
function version_fields() {
    local raw="${RELEASE_TAG#v}"
    if [[ "$RELEASE_TAG" == nightly ]]; then
        raw=$(sed -nE 's/^pub const BUILD_VERSION: &str = "([0-9]+\.[0-9]+\.[0-9]+)";$/\1/p' \
            "$RUST_DIR/crates/cli/src/config.rs")
        [[ -n "$raw" ]] || die "could not read the Rust CLI build version for nightly"
    fi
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
    PRERELEASE=true
    if [[ "$RELEASE_TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        PRERELEASE=false
    fi
    if [[ "$RELEASE_TAG" == nightly ]]; then
        local dev_date
        dev_date=$(date -u +%Y%m%d)
        PACKAGE_VERSION="${V_MAJOR}.${V_MINOR}.$((10#$V_PATCH + 1))~dev.${dev_date}"
    elif [[ -n "$RAW_SUFFIX" ]]; then
        # A version tag with a suffix sorts below its corresponding release.
        PACKAGE_VERSION="${V_MAJOR}.${V_MINOR}.${V_PATCH}~${RAW_SUFFIX}"
    else
        PACKAGE_VERSION="${V_MAJOR}.${V_MINOR}.${V_PATCH}"
    fi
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
    local -a build_env=(env)
    if [[ "$HOST_OS" == linux ]]; then
        # An inherited encoded value takes precedence over RUSTFLAGS.
        build_env+=(-u CARGO_ENCODED_RUSTFLAGS)
    fi
    if [[ -n "$linker" ]]; then
        build_env+=("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=$linker")
        build_env+=("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$linker")
        ok "static libstdc++: no libstdc++.so.6 dependency"
    fi
    # Pin the instruction set here too, not only in the workflow: a manual run
    # otherwise falls back to `.cargo/config.toml`'s `target-cpu=native` while
    # the package is still named `x86_64-v3`, so it can fault on an older CPU.
    if [[ "$HOST_OS" == linux ]]; then
        case "$HOST_ARCH" in
            amd64)
                build_env+=("RUSTFLAGS=-C link-arg=-fuse-ld=mold -C target-cpu=x86-64-v3")
                # RocksDB's C side; `-mpclmul` because no x86-64-vN level defines
                # `__PCLMUL__` and `crc32c.cc` needs it.
                build_env+=("CFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v3 -mpclmul")
                build_env+=("CXXFLAGS_x86_64_unknown_linux_gnu=-march=x86-64-v3 -mpclmul")
                ;;
            arm64)
                # Keep the C++ release's ARMv8-A baseline. Use RUSTFLAGS to
                # replace the workspace's native CPU flag because RocksDB's
                # build script reads the first target-cpu option.
                build_env+=("RUSTFLAGS=-C link-arg=-fuse-ld=mold -C target-cpu=generic")
                build_env+=("CFLAGS_aarch64_unknown_linux_gnu=-march=armv8-a")
                build_env+=("CXXFLAGS_aarch64_unknown_linux_gnu=-march=armv8-a")
                # jemalloc aborts at startup when the kernel page size exceeds
                # its compiled page size. Build for 64K so the package runs on
                # 4K, 16K and 64K arm64 kernels.
                build_env+=("JEMALLOC_SYS_WITH_LG_PAGE=16")
                ;;
        esac
    fi
    # `RUSTC_WRAPPER` is cleared so a sccache binary that is not installed does
    # not fail the build; the release job installs the pinned toolchain itself.
    # `.cargo/config.toml` wraps the C/C++ compilers with sccache too, so when
    # the wrapper is cleared point the build scripts at the plain compilers.
    # Appended to `build_env` rather than kept in a separate array: macOS runs
    # this under bash 3.2, where expanding an empty array under `set -u` is an
    # unbound-variable error.
    local rustc_wrapper="${RUSTC_WRAPPER:-}"
    if [[ -z "$rustc_wrapper" ]]; then
        build_env+=("CC=${CC:-clang}" "CXX=${CXX:-clang++}")
    fi
    ( cd "$RUST_DIR" \
        && "${build_env[@]}" RUSTC_WRAPPER="$rustc_wrapper" \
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

# Both packages need the dictionary tree from the resource submodule.
function require_resource() {
    local dir="$WORKSPACE/resource"
    [[ -f "$dir/rag/huqie.trie" ]] || die "dictionary resources are missing. Run 'git submodule update --init resource'."
    printf '%s\n' "$dir"
}

function stage_resources() {
    local source="$1" dest="$2"
    mkdir -p "$dest"
    tar -C "$source" --exclude=.git --exclude=.gitignore -cf - . | tar -C "$dest" -xf -
}

# stage_runtime <tree>
#
# The layout mirrors what CPack produced, so the paths in the shipped systemd
# unit (`/usr/bin/infinity`, `/usr/etc/infinity_conf.toml`) and in
# `conf/postinst` stay correct.
function stage_runtime() {
    local tree="$1"
    rm -rf "$tree"
    mkdir -p "$tree/usr/bin" "$tree/usr/etc"

    install -m 0755 "$RUST_DIR/target/release/infinity" "$tree/usr/bin/infinity"
    # The server validates the config against its build version. The nightly
    # suffix belongs to the package version and file names.
    install -m 0644 "$WORKSPACE/conf/infinity_conf.toml" "$tree/usr/etc/infinity_conf.toml"
    if [[ "$HOST_OS" == linux ]]; then
        mkdir -p "$tree/usr/lib/systemd/system"
        install -m 0644 "$WORKSPACE/conf/infinity.service" "$tree/usr/lib/systemd/system/infinity.service"
    fi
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

    # Name the archives by path to force a static link, and derive that path
    # from the .pc file so it works with any tarball installation prefix.
    local embedded_libs="-Wl,-Bstatic -lstdc++ -Wl,-Bdynamic -lm -lpthread -ldl"
    if [[ "$HOST_OS" == darwin ]]; then
        # The storage client's native trust store uses the system frameworks.
        embedded_libs="-lc++ -lm -lpthread -liconv -framework Security -framework CoreFoundation"
    fi
    cat > "$tree/usr/lib/pkgconfig/infinity-embedded.pc" <<EOF
prefix=\${pcfiledir}/../..
exec_prefix=\${prefix}
libdir=\${prefix}/lib
includedir=\${prefix}/include/infinity
resourcedir=\${prefix}/share/infinity-dev/resource

Name: infinity-embedded
Description: The embedded Infinity document engine (Rust, static)
Version: ${version}
Libs: \${libdir}/libinfinity_embedded.a ${embedded_libs}
Cflags: -I\${includedir}
EOF
    cat > "$tree/usr/lib/pkgconfig/infinity-analyzer.pc" <<EOF
prefix=\${pcfiledir}/../..
exec_prefix=\${prefix}
libdir=\${prefix}/lib
includedir=\${prefix}/include/infinity
resourcedir=\${prefix}/share/infinity-dev/resource

Name: infinity-analyzer
Description: The Infinity text analyzers (Rust, static)
Version: ${version}
Libs: \${libdir}/librag_analyzer.a -lm -lpthread
Cflags: -I\${includedir}
EOF
    # A host without pkg-config reads this instead of guessing the flags.
    mkdir -p "$tree/usr/share/doc/infinity-dev"
    local prefix=/usr
    [[ "$HOST_OS" != darwin ]] || prefix=/usr/local
    cat > "$tree/usr/share/doc/infinity-dev/LINKING" <<EOF
Both libraries are static archives. Link either one into your binary:

  cc app.c \$(pkg-config --cflags --libs infinity-embedded)
  cc app.c \$(pkg-config --cflags --libs infinity-analyzer)

Or use the paths for your installation prefix directly, for example:

  cc app.c -I${prefix}/include/infinity ${prefix}/lib/libinfinity_embedded.a ${embedded_libs}

  cc app.c -I${prefix}/include/infinity ${prefix}/lib/librag_analyzer.a -lm -lpthread

The development package installs dictionaries under ${prefix}/share/infinity-dev/resource.
Pass the dictionary directory to RAGAnalyzer_Open or RAGAnalyzer_Create.
The following command prints the installed directory.

  pkg-config --variable=resourcedir infinity-analyzer

For an embedded engine that uses the bundled dictionaries, set
INFINITY_RESOURCE_PATH to that directory before starting the engine.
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
    local requires_line="" files_block install_extra="" scriptlets=""
    if [[ -n "$requires" ]]; then
        requires_line="Requires:       ${requires}"
    fi
    if [[ "$name" == "infinity" ]]; then
        files_block=$'/usr/bin/infinity\n/usr/lib/systemd/system/infinity.service\n/usr/etc/infinity_conf.toml\n/usr/share/infinity'
        # The new package stops the unit before replacing files. Restore it
        # at the end of the transaction, after any old package's removal script.
        scriptlets=$(cat <<'SCRIPTLETS'
%pre
if [ "$1" -gt 1 ] && systemctl is-active --quiet infinity; then
    systemctl stop infinity || exit $?
    : > /run/infinity.was-active
fi

%preun
if [ "$1" -eq 0 ]; then
    systemctl stop infinity 2>/dev/null || true
    rm -f /run/infinity.was-active
fi

%posttrans
SCRIPTLETS
        )
        scriptlets+=$'\n'"$(cat "$WORKSPACE/conf/postinst")"
    else
        # The 64-bit RPM targets search lib64/pkgconfig. List only our .pc
        # files so the system can own the directory with its own permissions.
        local pkgconfig_dir=/usr/lib64/pkgconfig
        install_extra="mkdir -p %{buildroot}${pkgconfig_dir}
mv %{buildroot}/usr/lib/pkgconfig/*.pc %{buildroot}${pkgconfig_dir}/"
        files_block="/usr/lib/libinfinity_embedded.a
/usr/lib/librag_analyzer.a
/usr/include/infinity
${pkgconfig_dir}/infinity-embedded.pc
${pkgconfig_dir}/infinity-analyzer.pc
/usr/share/infinity-dev
/usr/share/doc/infinity-dev"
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
${install_extra}

%files
${files_block}

${scriptlets}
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
# Stage a runtime package and a dev package in each supported format.
function make_packages() {
    section "Assembling packages for ${PACKAGE_ARCH}"
    DIST_DIR="$DIST_DIR" mkdir -p "$DIST_DIR"
    local rt_tree dv_tree resources
    resources=$(require_resource)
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

    PACKAGE_ASSETS=()
    local ver="$PACKAGE_VERSION"
    local asset_platform="${HOST_OS/darwin/macos}-${PACKAGE_ARCH/aarch64/arm64}"
    # GitHub normalizes tildes in asset filenames. Keep them in package metadata.
    local asset_version="${ver/\~/-}"
    local runtime_asset="infinity-${asset_platform}-${asset_version}"
    local dev_asset="infinity-dev-${asset_platform}-${asset_version}"
    stage_runtime "$rt_tree"
    stage_dev "$dv_tree" "$ver"
    stage_resources "$resources" "$rt_tree/usr/share/infinity/resource"
    # Keep ownership separate so runtime and development packages can
    # ship their own dictionary versions and be installed independently.
    stage_resources "$resources" "$dv_tree/usr/share/infinity-dev/resource"

    # tarball, for both platforms
    stage_tarball "$rt_tree" "$prefix" "$prefix" "$DIST_DIR/${runtime_asset}.tar.gz"
    stage_tarball "$dv_tree" "$dev_prefix" "$dev_prefix" "$DIST_DIR/${dev_asset}.tar.gz"
    PACKAGE_ASSETS+=("${runtime_asset}.tar.gz" "${dev_asset}.tar.gz")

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
            "$DIST_DIR/${runtime_asset}.deb"
        rpm "$rt_tree" "$ver" infinity "$RPM_ARCH" "$rpm_dep" \
            "Infinity: the AI-native database for LLM applications" \
            "$DIST_DIR/${runtime_asset}.rpm"

        # Dev: nothing is required at install time. The archives are
        # self-contained; a host that links one already has a C++ runtime,
        # and pinning a version here would refuse to install on a host whose
        # toolchain is older than the one that built the archive.
        deb "$dv_tree" "$ver" infinity-dev "$DEB_ARCH" "" \
            "Infinity development files: the embedded engine and the text analyzer" \
            "$DIST_DIR/${dev_asset}.deb"
        rpm "$dv_tree" "$ver" infinity-dev "$RPM_ARCH" "" \
            "Infinity development files: the embedded engine and the text analyzer" \
            "$DIST_DIR/${dev_asset}.rpm"
        PACKAGE_ASSETS+=("${runtime_asset}.deb" "${runtime_asset}.rpm"
                         "${dev_asset}.deb" "${dev_asset}.rpm")
    fi
    rm -rf "$rt_tree" "$dv_tree"

    ( cd "$DIST_DIR" && sha256sum "${PACKAGE_ASSETS[@]}" > SHA256SUMS )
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
        # Publish only distributions built from this checkout. The shared dist/
        # may contain previous SDK releases as well as the server packages.
        (
            set +x
            cd "$WORKSPACE"
            sdk_dist=$(mktemp -d)
            trap 'rm -rf "$sdk_dist"' EXIT
            uv run --python 3.13 python/infinity_sdk/prepare_huqie.py
            uv build --python 3.13 --out-dir "$sdk_dist"
            UV_PUBLISH_TOKEN="$PYPI_API_TOKEN" uv publish "$sdk_dist"/*.whl "$sdk_dist"/*.tar.gz
        )
    else
        echo "Skipping Python SDK publishing for prerelease $RELEASE_TAG."
    fi
}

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

    # Upload only files from this run, including when dist/ has older builds.
    ( cd "$DIST_DIR" && gh release upload "$RELEASE_TAG" "${PACKAGE_ASSETS[@]}" --clobber )
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
set_versions
detect_host
require_resource >/dev/null

section "Release ${RELEASE_TAG}"
echo "  package version: ${PACKAGE_VERSION}"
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
