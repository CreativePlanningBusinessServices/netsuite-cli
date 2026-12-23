#!/usr/bin/env bash
# Runs a Linux release binary in clean containers. Alpine has no glibc and Debian has no musl
# loader, so passing in both shows the binary depends on neither. Then checks that credentials
# outlive the container that saved them.
#
# Usage: scripts/linux-smoke-test.sh <path-to-binary>
set -euo pipefail

binary=$(realpath "$1")
name=$(basename "$binary")

for image in alpine:3 debian:stable-slim; do
  echo "== $image: $name --version"
  docker run --rm --network none -v "$binary:/usr/local/bin/$name:ro" "$image" "$name" --version
done

# Each `run` is a new container; only the home directory is shared between them.
home=$(mktemp -d)
run() {
  docker run --rm -i --network none --user "$(id -u):$(id -g)" -e HOME=/home/agent \
    -e NETSUITE_CLI_SECRET_STORE="${secret_store-file}" \
    -v "$home:/home/agent" -v "$binary:/usr/local/bin/$name:ro" debian:stable-slim "$name" "$@"
}

run account cert generate --key-out /home/agent/key.pem --cert-out /home/agent/cert.pem
echo "== without a secret store, adding an account is refused instead of losing the credentials"
if echo dummy-secret | secret_store='' run account add smoke --account-id 1234567 --flow m2m --client-id dummy --cert-id dummy --key /home/agent/key.pem 2>"$home/refused"; then
  echo "accepted credentials it cannot keep" >&2
  exit 1
fi
grep _SECRET_STORE=file "$home/refused"

echo "== a key piped to one container signs requests in the next"
run account add smoke --account-id 1234567 --flow m2m --client-id dummy --cert-id dummy --key - <"$home/key.pem"
rm "$home/key.pem"
# Offline, so a network error means the stored credentials were found and used; missing ones would
# be an auth error.
run account test 2>"$home/result" && exit 1
grep '"kind":"network"' "$home/result"

if find "$home/.config/$name/secrets" -type f ! -perm 600 | grep .; then
  echo "secrets are readable by other users" >&2
  exit 1
fi
