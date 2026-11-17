#!/usr/bin/env bash
# Build the web and backend images for one commit, for linux/amd64, and smoke-test the pair:
# nginx must serve the app and forward /api/ to the backend. Prints `web=IMAGE` and
# `backend=IMAGE` last. Usage: deploy/container/build-images.sh RELEASE_SHA
set -euo pipefail
cd "$(dirname "$0")/../.."
sha=${1:?release SHA}
web="agent-traces-web:$sha"
backend="agent-traces-backend:$sha"
docker build --platform linux/amd64 --build-arg "RELEASE_SHA=$sha" -f deploy/container/web.Dockerfile -t "$web" . >&2
docker build --platform linux/amd64 --build-arg "RELEASE_SHA=$sha" -f deploy/container/backend.Dockerfile -t "$backend" . >&2

# Smoke: the backend refuses to start without configuration, so serve a stub on 8081 and check
# that nginx serves the app and forwards /api/ to it.
network="agent-traces-smoke-$$"
docker network create "$network" >/dev/null
cleanup() { docker rm -f "web-$$" "stub-$$" >/dev/null 2>&1 || true; docker network rm "$network" >/dev/null 2>&1 || true; }
trap cleanup EXIT
docker run -d --rm --name "stub-$$" --network "$network" --entrypoint python "$backend" \
  -c 'import http.server as h
class S(h.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"stub")
h.HTTPServer(("0.0.0.0", 8081), S).serve_forever()' >/dev/null
docker run -d --rm --name "web-$$" --network "$network" -e "AGENT_TRACES_BACKEND_ORIGIN=http://stub-$$:8081" -p 127.0.0.1::8080 "$web" >/dev/null
port=$(docker port "web-$$" 8080 | head -1 | sed 's/.*://')
for _ in $(seq 30); do curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS "http://127.0.0.1:$port/" | grep -q '<div id="root">'
[[ "$(curl -fsS "http://127.0.0.1:$port/api/readiness")" == stub ]]
echo "smoke passed" >&2
printf 'web=%s\nbackend=%s\n' "$web" "$backend"
