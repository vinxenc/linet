#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")" # as `build.sh`, for a relative path
exec "${CARGO_TARGET_DIR:-../../target}/release/feed-api"
