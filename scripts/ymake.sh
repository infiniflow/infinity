#!/usr/bin/bash
#
# Build Infinity in the CI builder image.
#
# Run this from inside an Infinity checkout - the repository root or any
# directory below it. The checkout is located with `git rev-parse
# --show-toplevel`, and two marker files must be present there:
#
#   cmake/triplets/x64-linux-v3.cmake              the triplet this script builds with
#   .github/workflows/x64-x64-libstdc++.modules.json  copied into the sysroot below
#
# Outside a checkout it stops with an error instead of guessing a path.
#
# The image and every cmake argument are copied from
# .github/workflows/release.yml (packaging), so a local
# build resolves its dependencies exactly the way CI does. The parts that
# matter, and that are easy to get wrong:
#
#   * the vcpkg triplet. The image ships `vcpkg_installed` arms only for the
#     triplets it was built with; asking for `x64-linux` (the default) makes
#     vcpkg rebuild all ~222 ports from source. This script asks for
#     x64-linux-v3, which the v3 image has pre-installed and binary-cached.
#   * `-DVCPKG_OVERLAY_TRIPLETS`. The x64-linux-v3 triplet lives in the
#     checkout (cmake/triplets), not in the image's vcpkg tree.
#   * `-DVCPKG_CHAINLOAD_TOOLCHAIN_FILE` plus SYS_ROOT / GCC_TOOLCHAIN, which
#     that toolchain file expands when it builds each port.
#   * `-DCMAKE_CXX_STDLIB_MODULES_JSON`, pointing at a file that must first be
#     copied into the sysroot (see fix_stdlib_modules below).
#   * do NOT bind-mount $HOME/.cache/vcpkg. The image's own cache
#     (/root/.cache/vcpkg, ~150 ABI archives) is what turns the install into a
#     cache hit; a host cache built with another compiler or flag set only
#     replaces it with archives that miss, and every port is rebuilt.
#
# Usage:
#   ymake                          # restart/create the container and stop
#   ymake d [target ...]           # Debug build
#   ymake rd infinity test_main    # RelWithDebInfo build of two targets
#
# Modes: d (Debug), rd (RelWithDebInfo), r (Release).
# Targets: any cmake target, plus these pseudo-targets:
#   init   wipe and reconfigure the build directory (implicit on first use)
#   all    build everything
#   cpack  package the build directory
#   sdk    build the Python wheel

# The container name carries a hash of the checkout root, one container per
# checkout: two checkouts (say /mnt/infinity-a and /mnt/infinity-b) each get
# their own, so starting a build in one never `docker rm -f`s the other's.
container_base="infinity_build_x64_v3"
image="infiniflow/infinity-x64-x64-v3-builder:latest"

# The v3 image's pre-installed vcpkg arm and the sysroot it was built against.
triplet="x64-linux-v3"
sys_root="/x86_64-linux-gnu/x86_64-linux-gnu/sysroot/"
gcc_toolchain="/x86_64-linux-gnu/"
stdlib_modules_json="/x86_64-linux-gnu/lib/gcc/x86_64-linux-gnu/15.2.0/libstdc++.modules.json"
# The checkout copy placed at $stdlib_modules_json inside the container,
# exactly as the release workflow does it.
stdlib_modules_source=".github/workflows/x64-x64-libstdc++.modules.json"

# Resolve the checkout root from the current directory, or stop. Two marker
# files are checked so that a checkout of some other repository (or a directory
# that merely sits inside this one) is rejected with a reason rather than
# failing later inside cmake.
function find_checkout_root() {
    local top
    if ! top=$(git rev-parse --show-toplevel 2>/dev/null) || [ -z "$top" ]; then
        echo "ymake: not inside a git checkout." >&2
        echo "ymake: run it from the Infinity repository root or any directory below it." >&2
        exit 1
    fi
    if [ ! -f "$top/CMakeLists.txt" ] || [ ! -d "$top/cmake/triplets" ]; then
        echo "ymake: $top is not an Infinity checkout." >&2
        echo "ymake: expected CMakeLists.txt and cmake/triplets there." >&2
        exit 1
    fi
    if [ ! -f "$top/$stdlib_modules_source" ]; then
        echo "ymake: missing $top/$stdlib_modules_source" >&2
        echo "ymake: this file is copied into the container's sysroot; without it the build fails." >&2
        exit 1
    fi
    echo "$top"
}

release_tag=$(git describe --tags --match=v* --first-parent --always 2>/dev/null)

function get_build_parallel() {
    memory=$(free -m | awk '/Mem:/ {print $7}')
    memory=$(( ($memory + 999) / 1000 ))   # available mem, convert to GB, round up
    var=$(( ($memory) * 2 / 3 ))           # Divide by 1.5, round up
    cpu_cores=$(nproc)
    if (( cpu_cores < var )); then
        var=$cpu_cores
    fi
    # `free` can report under 700 MiB available, which rounds to 0 GB and would
    # pass `-j0`; cmake rejects zero before it ever invokes ninja.
    if (( var < 1 )); then
        var=1
    fi
    echo $var
}

function get_link_pool_size() {
    memory=$(free -m | awk '/Mem:/ {print $2}')
    memory=$(( ($memory + 999) / 1000 ))
    if [ $memory -le 8 ]; then
        var=1
    elif [ $memory -gt 8 ] && [ $memory -le 16 ]; then
        var=2
    elif [ $memory -gt 16 ] && [ $memory -le 32 ]; then
        var=3
    elif [ $memory -gt 32 ] && [ $memory -le 64 ]; then
        var=4
    elif [ $memory -gt 64 ]; then
        var=5
    fi
    echo $var
}

function create_container() {
    docker rm -f $container 2>/dev/null
    TZ=$(readlink -f /etc/localtime | awk -F '/zoneinfo/' '{print $2}')
    # Same mounts as the CI builder, plus $HOME and the checkout root so both are
    # visible at the same paths inside the container. When the checkout is not
    # under $HOME it needs its own mount, or cmake would be handed a path that
    # does not exist there. Deliberately absent: any mount over
    # /root/.cache/vcpkg - see the header.
    mounts=(-v "$HOME:$HOME")
    case "$root/" in
    "$HOME"/*) ;; # already covered by the $HOME mount
    *) mounts+=(-v "$root:$root") ;;
    esac
    docker run -d --privileged --name $container \
        -e TZ=$TZ \
        "${mounts[@]}" \
        -v /boot:/boot \
        -v /var/infinity:/var/infinity \
        --network host --hostname $container \
        "$image" >/dev/null
    fix_stdlib_modules
}

# libstdc++'s C++23 module metadata is not in the image; the CI builder
# workflow copies it from the checkout into the sysroot. Doing it here means
# `ymake init` works on a fresh container without a separate step.
function fix_stdlib_modules() {
    if docker exec "$container" bash -c \
        "cp '$root/$stdlib_modules_source' '$stdlib_modules_json'" 2>/dev/null; then
        echo "installed $stdlib_modules_json from $root/$stdlib_modules_source"
    else
        echo "ymake: could not copy $stdlib_modules_source into the container" >&2
        exit 1
    fi
}

# A running container is only reusable if **this** checkout is visible inside
# it. The name is already per checkout, and this second check catches a stale
# container whose mount was removed.
function container_is_usable() {
    docker ps --format '{{.Names}}' | grep -qw "^$container$" || return 1
    docker exec "$container" test -f "$root/CMakeLists.txt" 2>/dev/null
}

# The container writes as root; hand its outputs back to the caller so the next
# configure and any test run do not need sudo. Scoped to the build directory and
# the SDK wheel output - the rest of the checkout is only read.
function restore_ownership() {
    if [ "$(id -u)" = "0" ]; then
        return
    fi
    for path in "$build_dir" "$root/wheelhouse"; do
        [ -e "$path" ] || continue
        sudo chown -R "$(id -u):$(id -g)" "$path" 2>/dev/null || true
    done
}

function ymake() {
    root=$(find_checkout_root) || exit 1
    # One container per checkout root: a short digest keeps the name readable
    # and Docker-legal, and makes two checkouts independent.
    suffix=$(printf '%s' "$root" | md5sum 2>/dev/null | cut -c1-8)
    [ -n "$suffix" ] || suffix=$(printf '%s' "$root" | cksum | cut -d' ' -f1)
    container="${container_base}_${suffix}"

    if [ $# -eq 0 ]; then
        if container_is_usable; then
            docker restart $container >/dev/null
            fix_stdlib_modules
        else
            create_container
        fi
        echo "ymake: container $container is up; checkout root is $root"
        return
    fi
    if ! container_is_usable; then
        create_container
    fi

    mode=$1
    # arguments since $2
    targets=("${@:2}")
    build_type="Debug"
    build_dir_name=""
    build_dir=""
    pool_size=$(get_link_pool_size)

    case $mode in
    d)
        build_dir_name=cmake-build-debug
        build_type="Debug"
        ;;
    rd)
        build_dir_name=cmake-build-reldeb
        build_type="RelWithDebInfo"
        ;;
    r)
        build_dir_name=cmake-build-release
        build_type="Release"
        ;;
    *)
        echo "Invalid build mode: $mode, Shall be one of: d, rd, r."
        return 1
        ;;
    esac
    build_dir=$root/$build_dir_name

    if [ ${#targets[@]} -eq 0 ]; then
        targets=("all")
    fi
    if [ "${targets[0]}" != "init" ] && [ ! -f "$build_dir/CMakeCache.txt" ]; then
        targets=("init" "${targets[@]}")
    fi

    for target in "${targets[@]}"; do
        case $target in
        init)
            rm -rf "$build_dir" 2>/dev/null || sudo rm -rf "$build_dir"
            mkdir -p "$build_dir"
            # The cmake line from the CI release build, with the build directory
            # and type parameterised. $VCPKG_ROOT is expanded inside the
            # container, so it stays escaped here.
            docker exec "$container" bash -c "\
                git config --global safe.directory \"*\" && \
                cd '$root' && \
                SYS_ROOT=$sys_root GCC_TOOLCHAIN=$gcc_toolchain \
                cmake -G Ninja \
                    -DCMAKE_C_COMPILER=clang-20 \
                    -DCMAKE_CXX_COMPILER=clang++-20 \
                    -DCMAKE_TOOLCHAIN_FILE=\$VCPKG_ROOT/scripts/buildsystems/vcpkg.cmake \
                    -DVCPKG_CHAINLOAD_TOOLCHAIN_FILE='$root/cmake/toolchains/x86_64-linux-v3.cmake' \
                    -DVCPKG_OVERLAY_TRIPLETS='$root/cmake/triplets' \
                    -DVCPKG_TARGET_TRIPLET=$triplet \
                    -DCMAKE_CXX_STDLIB_MODULES_JSON=$stdlib_modules_json \
                    -DCMAKE_BUILD_TYPE=$build_type \
                    -DCPACK_PACKAGE_VERSION=${release_tag} \
                    -DCPACK_DEBIAN_PACKAGE_ARCHITECTURE=amd64 \
                    -DCMAKE_VERBOSE_MAKEFILE=ON \
                    -DCMAKE_JOB_POOLS:STRING=link=$pool_size \
                    -S '$root' -B '$build_dir'"
            ;;
        all)
            docker exec "$container" bash -c "cmake --build '$build_dir' -j$(get_build_parallel)"
            ;;
        cpack)
            docker exec "$container" bash -c "cd '$build_dir' && cpack"
            ;;
        sdk)
            docker exec "$container" bash -c "cd '$root' && rm -rf wheelhouse && pip3 wheel ./python/infinity_sdk -v -w wheelhouse --no-deps"
            ;;
        *)
            docker exec "$container" bash -c "cmake --build '$build_dir' --target $target -j$(get_build_parallel)"
            ;;
        esac
        status=$?
        # The container writes as root. Hand the outputs back even when the
        # target failed, or the next invocation needs sudo to touch them; keep
        # the build status so the failure is what the caller sees.
        restore_ownership
        if [ $status -ne 0 ]; then
            echo "Build of target $target failed."
            return $status
        fi
    done
}

ymake "$@"
