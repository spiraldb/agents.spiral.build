#!/usr/bin/env bash
# Keep the replayer running through transient failures, such as an unreachable stack. Each start
# folds what earlier runs ingested and resumes after the newest batch in the table, so a restart
# neither repeats nor skips one. Stops on a clean exit (SIGTERM). Arguments go to replayer.py.
set -u
cd "$(dirname "$0")/.."
while true; do
  uv run replayer/replayer.py "$@"
  status=$?
  if [ "$status" -eq 0 ]; then
    echo "replayer stopped"
    exit 0
  fi
  echo "[$(date +%H:%M:%S)] replayer exited with $status; restarting in 30 s"
  sleep 30
done
