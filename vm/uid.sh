#!/bin/bash
# uid.sh <label>: who can write in a bound folder.
L=$1; say(){ echo "[r] $L | $1 | ${*:2}"; }; W=$HOME/uid; mkdir -p $W; docker pull -q alpine >/dev/null
say "host" "$(id -u):$(id -g)"; say "guest" "$(limactl shell one id)"
for m in 755 777; do for u in 0 1000 $(id -u); do d=$W/$m-$u; mkdir -p $d; chmod $m $d; echo h > $d/host
 say "mode $m, uid $u" "$(docker run --rm -u $u:$u -v $d:/w alpine sh -c 'r=; for c in "touch /w/a" "mkdir /w/d" "sh -c \"echo x >> /w/host\"" "chmod 600 /w/a" "mv /w/a /w/b" "chown 1000:1000 /w/b"; do eval "$c" 2>/dev/null && r="$r ok" || r="$r NO"; done; echo "create/mkdir/edit/chmod/mv/chown:$r sees host file as $(stat -c %u:%g /w/host)"') on host: $(stat -c %u:%g $d/b 2>/dev/null)"; done; done
