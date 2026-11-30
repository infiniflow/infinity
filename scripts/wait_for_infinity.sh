#!/bin/bash
# Wait until the Infinity HTTP admin endpoint reports a live node.
#
# The check reads the JSON body, not just "the port answered": a server that
# is up but has not registered a node yet (or answers an error page) must not
# be declared ready. `jq` is not assumed to be on the runner, so the field is
# extracted with `sed` and validated as an exact token.

ADMIN_URL=${ADMIN_URL:-http://localhost:23820/admin/node/current}
WAIT_TIMEOUT=${WAIT_TIMEOUT:-60}

deadline=$(( $(date +%s) + WAIT_TIMEOUT ))
while :; do
    body=$(curl -fsS --max-time 3 "$ADMIN_URL" 2>/dev/null) || body=""
    status=$(printf '%s' "$body" \
        | sed -n 's/.*"status"[[:space:]]*:[[:space:]]*"\([A-Za-z_]*\)".*/\1/p')
    case "$status" in
        started|alive)
            echo "Infinity is ready! (status: $status)"
            exit 0
            ;;
    esac
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "Warning: Infinity is unhealthy after ${WAIT_TIMEOUT}s" >&2
        [ -n "$body" ] && echo "last response: $body" >&2
        exit 1
    fi
    echo "Waiting for Infinity to be healthy... (status: ${status:-unreachable})"
    sleep 5
done
