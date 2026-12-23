#!/usr/bin/env bash
# Checks that a Linux binary works behind an HTTPS-inspecting proxy, as in cloud agent sandboxes,
# where the proxy's CA is only in the system store. mitmproxy stands in for the proxy.
#
# Usage: scripts/linux-proxy-test.sh <path-to-binary>
set -euo pipefail

binary=$(realpath "$1")
name=$(basename "$binary")
work_dir=$(mktemp -d)
network="$name-proxy-test"
proxy="$name-mitmproxy"

cleanup() {
  docker rm -f "$proxy" >/dev/null 2>&1 || true
  docker network rm "$network" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker network create "$network" >/dev/null
docker run -d --name "$proxy" --network "$network" mitmproxy/mitmproxy:11 mitmdump >/dev/null
for _ in $(seq 1 30); do
  docker cp "$proxy:/home/mitmproxy/.mitmproxy/mitmproxy-ca-cert.pem" "$work_dir/ca.crt" 2>/dev/null && break
  sleep 1
done
test -s "$work_dir/ca.crt"

# `update --check` makes one HTTPS request, to the GitHub API.
check_for_update() {
  docker run --rm --network "$network" -e "HTTPS_PROXY=http://$proxy:8080" -e GITHUB_TOKEN \
    -v "$binary:/usr/local/bin/$name:ro" "$@" debian:stable-slim "$name" update --check
}

echo "== proxy CA not trusted: the request must fail"
if check_for_update; then
  echo "accepted a certificate from an unknown CA, or bypassed the proxy" >&2
  exit 1
fi
echo "== proxy CA in the system store: the request must succeed"
check_for_update -v "$work_dir/ca.crt:/etc/ssl/certs/ca-certificates.crt:ro"
