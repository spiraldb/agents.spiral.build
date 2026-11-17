#!/usr/bin/env bash
# Run a script of replayer/ with uv. Until a released spiral-sdk has `Table.ingest`, set
# SPIRAL_SDK to a spiral-sdk checkout that has it, which then takes the released one's place.
set -euo pipefail
cd "$(dirname "$0")"
if [ -n "${SPIRAL_SDK:-}" ]; then
  exec uv run --with-editable "$SPIRAL_SDK" "$@"
fi
exec uv run "$@"
