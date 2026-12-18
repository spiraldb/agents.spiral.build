#!/usr/bin/env bash
# Test the web image with only loopback access and synthetic OAuth parameters.
set -euo pipefail
docker run --rm -i --network none --platform linux/amd64 "${1:?web image}" sh -es <<'TEST'
# Echo the original URL from a local backend to check that nginx still forwards the query.
cat >/etc/nginx/conf.d/stub.conf <<'NGINX'
server {
    listen 127.0.0.1:8081;
    access_log off;
    return 200 $request_uri;
}
NGINX
/docker-entrypoint.sh nginx >/tmp/access.log

web=http://127.0.0.1:8080
callback='/oauth/cookie/callback?code=test-code&state=test-state'
test "$(wget -qO- "$web$callback")" = "$callback"
test "$(wget -qO- "$web/session")" = /session
wget -qO /dev/null --user-agent test-browser --header "Referer: https://agents.spiral.build$callback" \
    "$web/sessions?range=test-range"

# Inspect the old hostname's redirect without a request to the public app.
printf 'GET %s HTTP/1.1\r\nHost: agent-traces.spiral.build\r\nConnection: close\r\n\r\n' "$callback" |
    nc -w 5 127.0.0.1 8080 | grep -Fq "Location: https://agents.spiral.build$callback"

if grep -Eq 'test-code|test-state|test-range' /tmp/access.log; then
    echo 'nginx logged a query or referrer' >&2
    exit 1
fi
grep -Fq '"GET /oauth/cookie/callback HTTP/1.1" 200 ' /tmp/access.log
grep -Eq '"GET /sessions HTTP/1.1" 200 [0-9]+ "-" "test-browser"' /tmp/access.log
grep -Fq '"GET /oauth/cookie/callback HTTP/1.1" 301 ' /tmp/access.log
TEST
