#!/bin/sh
# Build the Tailscale sidecar (devsbts/), static (CGO_ENABLED=0), with
# scripts/devsbts-tags.sh's tags, for the host or the GOOS/GOARCH set in the
# environment, into target/devsbts/<goos>-<goarch>/devsbts. Rerun when
# devsbts/ changes.
# Prereq: Go 1.21 or later; an older one than devsbts/go.mod's toolchain line
# fetches that version (GOTOOLCHAIN=auto).
set -eu
cd "$(dirname "$0")/.."
tags="$(scripts/devsbts-tags.sh)"
cd devsbts
target="$(go env GOOS)-$(go env GOARCH)"
out="../target/devsbts/$target"
mkdir -p "$out"
CGO_ENABLED=0 go build -tags "$tags" -trimpath -ldflags "-s -w" -o "$out/devsbts" .
printf '%s: %s bytes\n' "$target" "$(wc -c < "$out/devsbts" | tr -d ' ')"
