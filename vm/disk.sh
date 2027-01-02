#!/bin/bash
# disk.sh <label> [docker run flags]: blocks taken on the host at each step, by df.
L=$1; shift; IMG=node:24-bookworm
say(){ echo "[r] $L | $1 | ${*:2}"; }; now(){ date +%s%N; }; since(){ echo "$(( ($(now)-$1)/1000000 ))ms"; }
df1(){ sync; df -B1M --output=used / "$HOME/.lima" 2>/dev/null | tail -n +2 | sort -u | awk '{s+=$1} END {print s}'; }
# used: once the guest has written out, and the figure has been still for 15 s
used(){ local a b n=0 k=0; [ -n "$G" ] && limactl shell $G sudo sync; a=$(df1); while [ $n -lt 3 ] && [ $k -lt 24 ]; do sleep 5; b=$(df1); [ $((b-a)) -le 2 ] && [ $((a-b)) -le 2 ] && n=$((n+1)) || n=0; a=$b; k=$((k+1)); done; echo $a; }
step(){ local n; n=$(used); say "$1" "$((n-U))MB"; U=$n; }
work(){ docker exec -w /root "$1" sh -c 'mkdir -p sp && cd sp && echo "{\"name\":\"x\",\"version\":\"1.0.0\"}" > package.json && npm i --no-audit --no-fund typescript webpack webpack-cli eslint jest vite react react-dom next >/dev/null 2>&1; du -sm /root | cut -f1'; }
if [[ $L == lima* ]]; then
  limactl delete -f one two >/dev/null 2>&1; df -T "$HOME/.lima" | tail -1
  say "base, du" "$(du -sm ~/.lima/base | cut -f1)MB"; say "cached guest image" "$(du -sm ~/.cache/lima | cut -f1)MB"; (cd ~/.lima/base; ls -las; qemu-img info disk)
  U=$(used)
  inst(){ a=$(now); limactl clone --tty=false base $1 >/dev/null 2>&1; say "$1 clone" "$(since $a)"; step "$1: copied"
    [ "$2" = overlay ] && { f=$(qemu-img info --output json ~/.lima/base/disk | jq -r .format); rm ~/.lima/$1/disk; qemu-img create -q -f qcow2 -b ~/.lima/base/disk -F $f ~/.lima/$1/disk; step "$1: disk made an overlay of the base"; }
    a=$(now); limactl start --tty=false $1 2>&1 | tail -n 2; G=$1; say "$1 boot" "$(since $a)"; export DOCKER_HOST=unix://$HOME/.lima/$1/sock/docker.sock
    docker run -d --name box $IMG sleep infinity >/dev/null; step "$1: booted, container made"
    say "$1 files written" "$(work box)MB"; step "$1: after npm install"
    docker exec box rm -rf /root/sp /root/.npm; limactl shell $1 sudo fstrim -a; step "$1: files deleted, trimmed"; }
  gone(){ G=; limactl stop $1 >/dev/null 2>&1; limactl delete -f $1 >/dev/null 2>&1; step "$1 removed"; }
  inst i1; gone i1; inst i2 overlay; gone i2
else
  U=$(used); docker pull -q $IMG >/dev/null; step "image pulled, shared"
  for i in i1 i2; do docker run "$@" -d --name $i $IMG sleep infinity >/dev/null; step "$i: container made"; say "$i files written" "$(work $i)MB"; step "$i: after npm install"; docker exec $i rm -rf /root/sp /root/.npm; step "$i: files deleted"; done
  docker rm -f i1 >/dev/null; step "i1 removed"
fi
true
