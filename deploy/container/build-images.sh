#!/usr/bin/env bash
# Build the backend's image for one commit, for linux/amd64, and smoke-test that it runs there.
# The page is the Worker's (worker/), which Cloudflare serves; this image is its origin. Prints
# `backend=IMAGE` last. Usage: deploy/container/build-images.sh RELEASE_SHA
set -euo pipefail
cd "$(dirname "$0")/../.."
sha=${1:?release SHA}
backend="agent-traces-backend:$sha"
native=$(mktemp -d)
trap 'rm -rf "$native"' EXIT
deploy/native-runtime.sh x86_64-unknown-linux-gnu "$native" >&2
# In GitHub Actions the layers live in the Actions cache (the workflow exposes its token), so a
# build compiles the backend's dependencies again only when Cargo.lock or a manifest changes.
backend_cache=()
if [[ -n "${ACTIONS_RUNTIME_TOKEN:-}" ]]; then
  backend_cache=(--cache-from type=gha,scope=backend --cache-to type=gha,mode=max,scope=backend)
fi
docker buildx build --load --platform linux/amd64 --build-arg "RELEASE_SHA=$sha" --build-context "native=$native" \
  ${backend_cache[@]+"${backend_cache[@]}"} -f deploy/container/backend.Dockerfile -t "$backend" . >&2

# Smoke: the backend binary runs on the target platform. It refuses to serve without its
# configuration and database, which the release's readiness probe checks instead.
docker run --rm --platform linux/amd64 "$backend" --help >/dev/null
echo "smoke passed" >&2
printf 'backend=%s\n' "$backend"
