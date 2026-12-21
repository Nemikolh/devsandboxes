#!/bin/sh
# Print the Go build tags the Tailscale sidecar (devsbts/) is built, vetted,
# tested and scanned with: every Tailscale feature compiled out but those
# tsnet needs and the ones --add names (docs/architecture/web/decisions.md,
# *The sidecar keeps only the Tailscale it uses*).
# Runs for the host whatever GOOS/GOARCH say, since a cross build calls it.
set -eu
cd "$(dirname "$0")/../devsbts"
GOOS= GOARCH= go run tailscale.com/cmd/featuretags --tsnet --min --add=acme,ipnbus,nattraversal,useproxy,bakedroots
