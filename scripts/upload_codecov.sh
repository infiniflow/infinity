#!/bin/bash

upload_file() {
  local name="$1"
  local flag="$2"
  local file="$3"
  echo "Uploading report with flag $flag..."

  if [ ! -f "$file" ]; then
    echo "$file does not exist"
    return 1
  fi

  # The token goes in through the environment only. Building a string and
  # `eval`ing it put the value in a variable that `echo` printed on every
  # attempt, so the secret ended up in the CI log.
  local args=(
    upload-process
    --disable-search
    --fail-on-error
    -n "$name"
    -F "$flag"
    -f "$file"
    -C "$CODECOV_COMMIT_SHA"
    --branch "$GITHUB_REF_NAME"
  )
  if [ -n "$PR_NUMBER" ] ; then
    args+=(--pr "$PR_NUMBER")
  fi

  RETRY_COUNT=0
  while [ $RETRY_COUNT -lt 5 ]; do
    echo "Uploading $file (flag: $flag), attempt $((RETRY_COUNT + 1))"
    if CODECOV_TOKEN="$CODECOV_TOKEN" codecov "${args[@]}"; then
      echo "Upload successful for $flag"
      return 0
    fi
    RETRY_COUNT=$((RETRY_COUNT+1))
    sleep 10
  done
  echo "Upload failed for $flag"
  return 1
}

success=true
upload_file "debug_unit_test_coverage" "debug unit test" "${ARTIFACTS_DIR}/coverage/debug_unit_test/coverage.lcov" || success=false
upload_file "debug_sqllogical_test_coverage" "debug sqllogical test" "${ARTIFACTS_DIR}/coverage/debug_sqllogical_test/coverage.lcov" || success=false
upload_file "debug_pysdk_test_coverage" "debug pysdk test" "${ARTIFACTS_DIR}/coverage/debug_pysdk_test/coverage.lcov" || success=false
upload_file "debug_http_test_coverage" "debug http test" "${ARTIFACTS_DIR}/coverage/debug_http_test/coverage.lcov" || success=false
upload_file "debug_parallel_test_coverage" "debug parallel test" "${ARTIFACTS_DIR}/coverage/debug_parallel_test/coverage.lcov" || success=false

if [ "$success" = false ]; then
  exit 1
fi

echo "All uploads successful!"
