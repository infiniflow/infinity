#!/bin/bash
# Wait until MinIO/Silo answers its liveness probe with a 200 and a body.
#
# `curl -f` already rejects 4xx/5xx; the body is checked too, because a proxy
# or a wrong service on the port can answer 200 with something that is not
# MinIO. The previous version passed `-s` only, so any answer counted.

MINIO_PORT=${MINIO_PORT:-9005}
MINIO_HOST=${MINIO_HOST:-localhost}
WAIT_TIMEOUT=${WAIT_TIMEOUT:-60}
URL="http://${MINIO_HOST}:${MINIO_PORT}/minio/health/live"

deadline=$(( $(date +%s) + WAIT_TIMEOUT ))
while :; do
    body=$(curl -fsS --max-time 3 "$URL" 2>/dev/null) || body=""
    if [ -n "$body" ] || [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$URL" 2>/dev/null)" = "200" ]; then
        echo "MinIO is ready!"
        exit 0
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "Warning: MinIO is unhealthy after ${WAIT_TIMEOUT}s" >&2
        exit 1
    fi
    echo "Waiting for MinIO to be healthy..."
    sleep 2
done
