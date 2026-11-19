#!/usr/bin/env bash
# Build the web and backend images for one commit, for linux/amd64, and smoke-test the pair:
# nginx must serve the app and forward /api/ to the backend. Prints `web=IMAGE` and
# `backend=IMAGE` last. Usage: deploy/container/build-images.sh RELEASE_SHA
set -euo pipefail
cd "$(dirname "$0")/../.."
sha=${1:?release SHA}
web="agent-traces-web:$sha"
backend="agent-traces-backend:$sha"
native=$(mktemp -d)
trap 'rm -rf "$native"' EXIT
deploy/native-runtime.sh x86_64-unknown-linux-gnu "$native" >&2
# In GitHub Actions the layers live in the Actions cache (the workflow exposes its token), so a
# build compiles the backend's dependencies again only when Cargo.lock or a manifest changes.
web_cache=() backend_cache=()
if [[ -n "${ACTIONS_RUNTIME_TOKEN:-}" ]]; then
  web_cache=(--cache-from type=gha,scope=web --cache-to type=gha,mode=max,scope=web)
  backend_cache=(--cache-from type=gha,scope=backend --cache-to type=gha,mode=max,scope=backend)
fi
docker buildx build --load --platform linux/amd64 --build-arg "RELEASE_SHA=$sha" ${web_cache[@]+"${web_cache[@]}"} \
  -f deploy/container/web.Dockerfile -t "$web" . >&2
docker buildx build --load --platform linux/amd64 --build-arg "RELEASE_SHA=$sha" --build-context "native=$native" \
  ${backend_cache[@]+"${backend_cache[@]}"} -f deploy/container/backend.Dockerfile -t "$backend" . >&2

# Smoke: the backend binary runs on the target platform. It refuses to serve without its
# configuration and database, so a busybox httpd stands in for it on 8081, and nginx must serve
# the app and forward /api/ to that stub.
docker run --rm --platform linux/amd64 "$backend" --help >/dev/null
stub_image="busybox:1.37.0@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec"
network="agent-traces-smoke-$$"
docker network create "$network" >/dev/null
cleanup() {
  docker rm -f "web-$$" "stub-$$" >/dev/null 2>&1 || true
  docker network rm "$network" >/dev/null 2>&1 || true
  rm -rf "$native"
}
trap cleanup EXIT
docker run -d --rm --name "stub-$$" --network "$network" "$stub_image" \
  sh -c 'mkdir -p /www/api && printf stub > /www/api/readiness && exec httpd -f -p 8081 -h /www' >/dev/null
docker run -d --rm --name "web-$$" --network "$network" -e "AGENT_TRACES_BACKEND_ORIGIN=http://stub-$$:8081" -p 127.0.0.1::8080 "$web" >/dev/null
port=$(docker port "web-$$" 8080 | head -1 | sed 's/.*://')
for _ in $(seq 30); do curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS "http://127.0.0.1:$port/" | grep -q '<div id="root">'
[[ "$(curl -fsS "http://127.0.0.1:$port/api/readiness")" == stub ]]
echo "smoke passed" >&2
printf 'web=%s\nbackend=%s\n' "$web" "$backend"
