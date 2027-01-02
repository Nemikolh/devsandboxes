#!/bin/bash
# dind.sh <label> [docker run flags]: docker in a container, with and without --privileged.
L=$1; shift; N=none; say(){ echo "[r] $L | $1 | ${*:2}"; }
ALL="--cap-add ALL --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined"
GO='mount -o remount,rw /sys/fs/cgroup 2>/dev/null || { umount /sys/fs/cgroup; mount -t cgroup2 none /sys/fs/cgroup; }; '
LOOP='truncate -s 20G /disk.img; mknod -m 660 /dev/loop-control c 10 237 2>/dev/null; for i in 0 1 2 3; do mknod -m 660 /dev/loop$i b 7 $i 2>/dev/null; done; apk add -q e2fsprogs; mkfs.ext4 -q /disk.img; mkdir -p /var/lib/docker; mount -o loop /disk.img /var/lib/docker; '
try(){ local n=$1 pre=$2; shift 2; docker rm -fv $N >/tmp/rm 2>&1 || say "removing the last one" "$(tail -c 200 /tmp/rm)"; N=dd$RANDOM
  docker run "${R[@]}" -d --name $N -e DOCKER_TLS_CERTDIR= "$@" --entrypoint sh docker:dind -c "echo nameserver 1.1.1.1 > /etc/resolv.conf; $pre exec dockerd-entrypoint.sh dockerd" >/tmp/o 2>&1 || { say "$n" "no start: $(tail -c 220 /tmp/o | tr '\n' ' ')"; return; }
  for i in $(seq 25); do timeout 10 docker exec $N docker info >/dev/null 2>&1 && break; sleep 1; done
  s=$(date +%s%N); r=$(timeout 90 docker exec $N docker run --rm alpine wget -qO- https://registry.npmjs.org/left-pad/latest 2>&1 | tail -c 60 | tr '\n' ' '); e=$((($(date +%s%N)-s)/1000000))
  b=$(timeout 90 docker exec $N sh -c 'printf "FROM alpine\nRUN apk add -q git && git --version\n" | docker build -q - 2>&1' | tail -c 80 | tr '\n' ' ')
  say "$n" "driver $(timeout 10 docker exec $N docker info -f '{{.Driver}}' 2>&1 | tail -1) | run+internet ${e}ms [$r] | build [$b]"
  [[ $r == *'}'* ]] || docker logs $N 2>&1 | grep -E "level=(error|fatal)|denied" | tail -n 2 | cut -c1-500; }
R=("$@"); docker pull -q docker:dind >/dev/null
try "privileged" ""  --privileged
try "all caps, volume" "$GO" $ALL -v v1:/var/lib/docker
try "all caps, tmpfs" "$GO" $ALL --tmpfs /var/lib/docker:size=3g --memory 4g
for i in 1 2 3; do try "all caps, loop disk" "$GO $LOOP" $ALL --device-cgroup-rule "b 7:* rmw" --device-cgroup-rule "c 10:237 rmw"; done
docker rm -fv $N >/dev/null 2>&1; true
