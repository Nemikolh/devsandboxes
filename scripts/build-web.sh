#!/bin/sh
# Build the web dashboard's page (web/, Vite) into target/web/dist, where
# build.rs picks it up for embedding. Rerun when web/ changes.
# Prereq: pnpm (and the Node version web/package.json names)
set -eu
cd "$(dirname "$0")/.."
pnpm --dir web install --frozen-lockfile
pnpm --dir web build
rm -rf target/web/dist
mkdir -p target/web
cp -R web/dist target/web/dist
printf 'web: %s files\n' "$(find target/web/dist -type f | wc -l | tr -d ' ')"
