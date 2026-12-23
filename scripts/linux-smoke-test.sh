#!/usr/bin/env bash
# Runs a Linux release binary in clean containers. Alpine has no glibc and Debian has no musl
# loader, so passing in both shows the binary depends on neither.
#
# Usage: scripts/linux-smoke-test.sh <path-to-binary>
set -euo pipefail

binary=$(realpath "$1")
name=$(basename "$binary")

for image in alpine:3 debian:stable-slim; do
  echo "== $image: $name --version"
  docker run --rm --network none -v "$binary:/usr/local/bin/$name:ro" "$image" "$name" --version
done
