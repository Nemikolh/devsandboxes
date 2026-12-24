#!/bin/sh
# Installs the gVisor release CI tests against into /usr/local/bin and
# registers it with docker, keeping what a container writes outside its
# mounts across a stop (`--overlay2=none`). x86_64 Linux only.
set -eu
version=20261221.0
sha512=d0c91b4fc45192c864f18097fbe455f475c7841c361fa1509686769693525e5eb4f3d30e1ddebc2fa3bd49aca3b9ef954c2459c108c12a290df95ba237db116f
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL --retry 3 -o "$dir/gvisor.tar.zstd" \
  "https://storage.googleapis.com/gvisor/releases/release/$version/x86_64/gvisor.tar.zstd"
echo "$sha512  $dir/gvisor.tar.zstd" | sha512sum -c -
sudo tar --zstd -xf "$dir/gvisor.tar.zstd" -C /usr/local/bin
sudo /usr/local/bin/runsc install -- --overlay2=none
sudo systemctl restart docker
/usr/local/bin/runsc --version
