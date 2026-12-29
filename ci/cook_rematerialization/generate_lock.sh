#!/usr/bin/env bash
set -euo pipefail

cd /repo/tests/fixtures/cook-rematerialization
SOLDR_CACHE_DIR="/tmp/cook-remat-lock-soldr" /tools/soldr cargo generate-lockfile
