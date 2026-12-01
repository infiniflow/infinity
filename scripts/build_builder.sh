#!/bin/bash
# Build the five builder images used by the release and CI pipelines.
#
# Each step is checked: without `set -e` (or an explicit `|| exit`), a failing
# `docker build` in the middle of the list left the earlier images in place and
# the script still exited 0, so the pipeline proceeded with a stale builder.
set -euo pipefail

targets=(
    infinity-x64-arm64-builder
    infinity-x64-x64-v1-builder
    infinity-x64-x64-v2-builder
    infinity-x64-x64-v3-builder
    infinity-x64-x64-v4-builder
)

for target in "${targets[@]}"; do
    echo "== building $target =="
    docker build -f ./scripts/Dockerfile_infinity_builder_ubuntu22 \
        --target "$target" -t "$target" .
done

echo "All builder images built."
