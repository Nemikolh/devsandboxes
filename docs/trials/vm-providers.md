# Trial: Lima and Kata as providers of a VM per instance

What it costs to give each instance a VM of its own with Lima or with Kata
Containers, and whether docker there still does what devsandbox asks of it.
Measured on 2027-01-01 to choose which provider `isolation = "vm"`
([plan](../plans/active/isolation.md)) gets first. Everything needed to run
it again is [below](#running-it-again). A trial is a record of one day: it
isn't updated when the code or the providers change; a new run is a new file.

## In short

- **Lima** does nearly all that plain docker does. It is slow to create,
  shared folders are slow, and with virtiofs on Linux a container's user
  whose uid isn't yours can't create files in one.
- **Kata** is over ten times quicker to create and lighter at first, on the host's
  own engine, but it empties a host file in one kind of mount, leaves `exec`
  clients hanging when a container ends, and can't start a privileged
  container, so no docker inside.
- **Both** refuse a host socket bound in, and no file watcher inside sees a
  host edit.

## What was compared

| name | what |
|---|---|
| `docker` | the baseline: docker 29.4.2, runc |
| `kata-rust` | Kata 4.5.0 on the same docker, its Rust runtime, QEMU, as its release configures it |
| `kata-go` | the same with the Go runtime, which Kata deprecates but its docker guide uses |
| `lima-9p` | Lima 2.3.2, QEMU 10.2.1, an Ubuntu 24.04 guest with 2 CPUs, 4 GB and docker in it, folders shared by 9p (Lima's default with QEMU) |
| `lima-virtiofs` | the same, folders shared by virtiofs (which Lima calls experimental on Linux) |

Each on a fresh GitHub `ubuntu-latest` machine: 4 CPUs, 16 GB, kernel
7.0.0-1024-azure. For Lima, one base guest is made, then cloned per instance,
as devsandbox would; the docker client runs on the host and talks to the
engine in the clone.

## How it was measured

Four scripts and a workflow, [below](#the-files). Each prints `[r]` lines:
who, what, result.

| script | what it does | why |
|---|---|---|
| `setup.sh` | installs the one under test, times the download and, for Lima, the base, two clones, a stop and a start | the cost of installing, creating, starting |
| `checks.sh` | one container with the options devsandbox uses (`--init`, networks, a port, binds, a volume, a tmpfs, a restart policy), then each thing devsandbox does to it: `exec` with stdio, a terminal, a user; ports, service names, `top`, `stats`, `cp`, stop and start. Then file speed and memory | finds what is missing |
| `deep.sh` | what people report going wrong: a file bound inside a bound dir, `exec -i` whose input closes early, one `exec` kept busy for 150 s beside four loops of others (the shape of devsandbox's helper), 25 stops and starts, two networks, signals, docker in docker | proves or drops each objection |
| `hang.sh` | keeps an `exec` open and ends the container by `stop`, by `kill` and by itself, 25 times each; then starts `exec`s while it ends. 25 s without an answer is a hang. After each, `inspect`, `ps` and `rm` must answer | devsandbox always has an `exec` open |
| `suite` job | devsandbox's own tests with `docker` in their name, against that engine, those needing gVisor left out | what devsandbox really does, not our idea of it |

- **Files**: `npm install` of nine packages with their dependencies (20,550
  files), then `find`, reading all, `git add`, `git status` and `rm`, once in
  a bound folder and once on the container's own disk.
- **Memory** is the resident memory of the processes that make the VM
  (QEMU, virtiofsd, Kata's shim, Lima's agent), before and 20 s after that
  work.

### What it can't tell

- The machines are VMs, so every VM here is a nested one, which is slower.
  Compare columns, not seconds with your own machine.
- Most times are from one run, and two machines of the same kind differ: the
  baseline's `npm install` took 14 to 18 s over three runs. Only large
  differences mean something.
- Resident memory counts pages QEMU and virtiofsd share twice, so the figure
  after work is an upper bound.
- Nothing was measured on a Mac, where Lima uses another hypervisor and
  another file sharing. GitHub's Macs can't run a VM.
- Not tried: GPUs, other hypervisors for Kata, many instances at once, days
  of uptime, pulling an image into each guest.

## Results

### Time, memory, size

| | `docker` | `kata-rust` | `kata-go` | `lima-9p` | `lima-virtiofs` |
|---|---|---|---|---|---|
| create | 0.2 s | 1.9-2.9 s | 2.8-2.9 s | 36 s (copy 16, boot 20) | 37 s (copy 17, boot 20) |
| start again | 0.2 s | 3.0 s | 2.9 s | 19 s | 20 s |
| `exec` of `true` | 47 ms | 40 ms | 32 ms | 76 ms | 86 ms |
| one small message over `exec -i`, median | 0.11 ms | 0.32 ms | 0.43 ms | 0.69 ms | 0.72 ms |
| memory before, after work | | 0.4, 3.8 GB | 0.4, 3.8 GB | 0.9 each, 3.8 GB | 0.9 each, 4.8 GB |
| downloaded, unpacked | | 1.0, 2.2 GB | 1.3, 2.1 GB | 37 MB, plus QEMU and a guest image | same |
| disk per instance, before its own files | | | | 3.1 GB | 3.1 GB |
| CPUs and memory with no limit set | the host's | 1, 2 GB | 1, 2 GB | the guest's | the guest's |

Lima's memory before work is for two guests running (1.85 GB); making the
base once took 62 to 73 s. Three idle containers on Kata took 0.35 GB
(`kata-rust`) and 0.45 GB (`kata-go`) of the host's available memory.

### Files

In seconds: a bound folder, then the container's own disk.

| | `docker` | `kata-rust` | `kata-go` | `lima-9p` | `lima-virtiofs` |
|---|---|---|---|---|---|
| `npm install` | 17.6, 9.1 | 36.8, 15.1 | 42.9, 18.7 | 143, 27.7 | 41.7, 12.9 |
| `find` with sizes | 0.1, 0.1 | 0.5, 0.5 | 0.5, 0.5 | 16.4, 0.2 | 0.6, 0.1 |
| read all | 0.5, 0.6 | 2.4, 2.3 | 2.7, 2.6 | 48.5, 0.7 | 5.1, 0.5 |
| `git add` | 7.9, 8.5 | 16.2, 16.1 | 18.9, 19.0 | 177, 9.1 | 27.5, 9.2 |
| `git status` | 0.1, 0.1 | 0.7, 0.7 | 0.8, 0.8 | 9.1, 0.1 | 0.6, 0.1 |
| `rm` | 0.8, 1.0 | 5.5, 4.4 | 6.7, 6.3 | 32.0, 1.3 | 10.0, 0.8 |

Kata's own disk is shared from the host too, hence no faster than a bind but
for `npm install`.

### What works

Everywhere: exit codes, a terminal, a user, an env and a dir in `exec`; 20 MB
each way; file and folder binds, a host edit read inside; a published port,
before and after a restart; `stats`, `cp`, `pause`, `TERM` and `KILL`; files
kept over 25 stops and starts and over a restart of docker; a service by IP;
two networks given at `run`. The busy `exec` had no garbled or lost message
in 150 s on any (33,000 to 508,000 messages, 2,700 to 8,400 other `exec`s).

Not everywhere:

| | `docker` | `kata-rust` | `kata-go` | `lima-9p` | `lima-virtiofs` |
|---|---|---|---|---|---|
| a file bound inside a bound dir | fine | **empties the host's file** | **empties it** | fine | fine |
| `exec` open when its container ends, of 75 | 0 hang | **16 hang** | **47 hang** | 0 | 0 |
| ... 6 short `exec`s at once, of those started | 0 of 150 | 1 of 150 | 5 of 114 | 0 of 150 | 0 of 150 |
| ... `exec`s started one after the other meanwhile, by round | 0 of 25 | 0 of 25 | 1 of 8 | 0 of 25 | 0 of 25 |
| output of an `exec -i` whose input is closed, of 30 | 30 | 30 | **1** | 30 | 30 |
| names of services and hosts on a network | yes | no | no | yes | yes |
| ... with `/etc/hosts` and `/etc/resolv.conf` written | | yes | yes | | |
| a network connected after the start | yes | no name for it | no name for it | yes | yes |
| `--privileged` docker in docker | yes | **doesn't start** | **doesn't start** | yes | yes |
| uid 1000 creates a file in a bound folder (mode 777, host uid 1001) | yes | yes | yes | yes, owned by 1001 | **no** |
| a host socket bound in | yes | refused | refused | refused | refused |
| a file watcher sees a host edit | yes | no | no | no | no |
| `docker top` | its processes | QEMU's | QEMU's | its processes | its processes |
| devsandbox's tests, of 97 | 97 | 94 | 94 | not run | 93 |

## Reading them

- **The emptied file**, with a read-only bind too, is
  [kata-containers#14699](https://github.com/kata-containers/kata-containers/issues/14699):
  the agent truncates the target before mounting on it. The fix
  ([#14706](https://github.com/kata-containers/kata-containers/pull/14706))
  wasn't merged on that day. A folder bound inside a bound folder is fine.
- **The hang** is the client's: `inspect`, `ps` and `rm` answered after each
  one. `kata-go` has fewer rounds of the last two kinds as the script's time
  ran out on its hangs. How often it happens varies: an earlier run of the same script had 6
  of 75 (`kata-rust`) and 43 of 75 (`kata-go`).
- **Kata's three failing tests** expect docker's seccomp profile to refuse
  something. The guest doesn't apply it.
- **Kata and docker in docker**: the privileged container is refused over the
  host's devices, which docker passes in.
- **Lima's four failing tests**: in at least one, a user of the container
  can't create a file in the workspace. devsandbox sees a VM and takes its
  file share to map owners, as Docker Desktop's does
  (`runtime::identity`); Lima's virtiofsd runs as you and can only create
  files as you. Giving the container's user your uid, as devsandbox does on a
  native Linux engine, should fix it, which wasn't tried. The one about git
  hooks (`the_sandboxs_hooks_stay_in_it_…`) isn't explained. An earlier run
  of these tests over 9p failed only the workspace one.
- **9p** is too slow to use for a source tree.

## Running it again

On a fork or a branch of this repository, with GitHub Actions; about 45
minutes, nine machines at once.

```sh
git switch -c vm-trial
git rm -rq .github/workflows
awk '/^### `/ { gsub(/[#` ]/, ""); f = $0; next }
     /^```/ { if (p) { p = 0; f = "" } else if (f) { p = 1; system("mkdir -p $(dirname " f ")") } next }
     p { print > f }' docs/trials/vm-providers.md
git add vm .github && git commit -m "ci: vm trial" && git push origin vm-trial
```

The `awk` writes out the files below. Then, once the run is over, its results
are the lines with `[r]`:

```sh
gh api --paginate 'repos/{owner}/{repo}/actions/runs/<run id>/jobs' --jq '.jobs[].id' |
  while read -r id; do
    gh api --allow-escape-sequences "repos/{owner}/{repo}/actions/jobs/$id/logs"
  done | grep -F '[r] '
```

(`gh run view --log` stops at the escape sequences in these logs.)

The `suite` jobs of Kata and Lima end in failure, by the tests above. Delete
the branch after. To try other versions, change `KATA` and `LIMA` in
`setup.sh`.

Outside GitHub, the scripts need a disposable Ubuntu machine with docker,
`gh`, `/dev/kvm` and `sudo`, and `GITHUB_ENV` naming a file to `source`
between steps. Don't run them on a machine you care about: they change
docker's configuration, restart it, and delete **every** container.

## The files

### `.github/workflows/vm-trial.yml`

```yaml
name: VM trial
on: push
env: {GH_TOKEN: "${{ github.token }}"}
jobs:
  measure:
    runs-on: ubuntu-latest
    timeout-minutes: 75
    strategy: {fail-fast: false, matrix: {on: [docker, kata-rust, kata-go, lima-9p, lima-virtiofs]}}
    steps:
      - uses: actions/checkout@v5
      - run: sudo rm -rf /usr/local/lib/android /opt/hostedtoolcache/CodeQL /usr/share/dotnet
      - run: bash vm/setup.sh ${{ matrix.on }}
      - run: bash vm/checks.sh ${{ matrix.on }} $VM_FLAGS
      - run: timeout 1500 bash vm/deep.sh ${{ matrix.on }} $VM_FLAGS
      - if: always()
        run: bash vm/hang.sh ${{ matrix.on }} $VM_FLAGS
  suite:
    runs-on: ubuntu-latest
    timeout-minutes: 60
    strategy: {fail-fast: false, matrix: {on: [docker, kata-rust, kata-go, lima-virtiofs]}}
    steps:
      - uses: actions/checkout@v5
      - run: sudo rm -rf /usr/local/lib/android /opt/hostedtoolcache/CodeQL /usr/share/dotnet
      - run: rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
      - uses: Swatinem/rust-cache@v2
        with: {cache-workspace-crates: true}
      - run: scripts/build-devsbd.sh
      - run: cargo test -p devsandbox --bins --no-run
        env: {DEVSANDBOX_DEVSBD_REQUIRED: "1"}
      - run: bash vm/setup.sh ${{ matrix.on }} default
      - run: |
          mkdir -p "$HOME/tmp"
          TMPDIR="$HOME/tmp" cargo test -p devsandbox --bins --no-fail-fast -- docker --skip gvisor --test-threads 2
        env: {DEVSANDBOX_DEVSBD_REQUIRED: "1"}
```

### `vm/setup.sh`

```sh
#!/bin/bash
# setup.sh docker|kata-rust|kata-go|lima-9p|lima-virtiofs [default]: makes the one under test
# answer as docker, and leaves VM_FLAGS (and DOCKER_HOST) for the next steps.
# With `default`, containers use it with no flag.
N=$1; say(){ echo "[r] $N | $1 | ${*:2}"; }; now(){ date +%s%N; }; since(){ echo "$(( ($(now)-$1)/1000000 ))ms"; }
keep(){ echo "$1" | tee -a "$GITHUB_ENV"; }
KATA=4.5.0; LIMA=2.3.2
say machine "$(nproc) cpus, $(free -m | awk '/Mem/{print $2}')MB, kernel $(uname -r), docker $(docker version -f '{{.Server.Version}}')"
case $N in
docker) keep VM_FLAGS= ;;
kata-*)
  sudo chmod 666 /dev/kvm; sudo modprobe -a vhost_vsock vhost_net
  case $N in kata-rust) K=kata-static S=/opt/kata/runtime-rs/bin;; kata-go) K=kata-go-static S=/opt/kata/bin;; esac
  a=$(now); gh release download $KATA -R kata-containers/kata-containers -p "$K-$KATA-amd64.tar.zst" -D /tmp; say download "$(since $a) $(du -m /tmp/$K-*.zst | cut -f1)MB"
  sudo tar --zstd -xf /tmp/$K-*.zst -C /; rm /tmp/$K-*.zst; say unpacked "$(sudo du -sm /opt/kata | cut -f1)MB"
  sudo python3 - $S/containerd-shim-kata-v2 $2 <<'P'
import json,os,sys
p="/etc/docker/daemon.json"; d=json.load(open(p)) if os.path.exists(p) else {}
d.setdefault("runtimes",{})["kata"]={"runtimeType":sys.argv[1]}
if len(sys.argv)>2: d["default-runtime"]="kata"
json.dump(d,open(p,"w"))
P
  sudo systemctl restart docker; say version "$($S/containerd-shim-kata-v2 --version)"
  say kernel "$(docker run --rm --runtime kata alpine uname -r | tail -n 1)"
  keep "VM_FLAGS=--runtime kata" ;;
lima-*)
  M=${N#lima-}; sudo chmod 666 /dev/kvm
  sudo apt-get update -qq; sudo apt-get install -y -qq qemu-system-x86 qemu-utils ovmf virtiofsd >/dev/null
  a=$(now); gh release download v$LIMA -R lima-vm/lima -p "lima-$LIMA-Linux-x86_64.tar.gz" -D /tmp; sudo tar -xf /tmp/lima-*.tar.gz -C /usr/local; say download "$(since $a)"
  say version "$(limactl --version), $(qemu-system-x86_64 --version | head -n 1)"
  cat > /tmp/base.yaml <<Y
minimumLimaVersion: 2.0.0
base: [template:_images/ubuntu-24.04]
vmType: qemu
cpus: 2
memory: 4GiB
disk: 30GiB
mountType: $M
mounts:
- {location: "$HOME", writable: true}
containerd: {system: false, user: false}
provision:
- mode: system
  script: |
    #!/bin/bash
    set -eux
    command -v docker >/dev/null 2>&1 && exit 0
    curl -fsSL https://get.docker.com | sh
    usermod -aG docker {{.User}}
probes:
- script: |
    #!/bin/bash
    timeout 200 bash -c "until [ -S /var/run/docker.sock ]; do sleep 1; done"
portForwards:
- guestSocket: /var/run/docker.sock
  hostSocket: "{{.Dir}}/sock/docker.sock"
Y
  q(){ "$@" 2>&1 | tail -n 2; }
  a=$(now); q limactl start --tty=false --timeout 15m --name base /tmp/base.yaml; say "make the base" "$(since $a)"
  limactl shell base sudo docker pull -q node:24-bookworm || exit 1; q limactl stop base
  for i in one two; do
    a=$(now); q limactl clone --tty=false base $i; c=$(since $a); a=$(now); q limactl start --tty=false $i; say "clone, boot" "$c $(since $a)"
  done
  q limactl stop two; a=$(now); q limactl stop one; c=$(since $a); a=$(now); q limactl start --tty=false one; say "stop, start" "$c $(since $a)"
  say "a guest on disk" "$(du -sm ~/.lima/one | cut -f1)MB"
  keep "DOCKER_HOST=unix://$HOME/.lima/one/sock/docker.sock"; keep VM_FLAGS= ;;
esac
```

### `vm/checks.sh`

```sh
#!/bin/bash
# checks.sh <label> [docker run flags]: what devsandbox asks of an engine, and what it costs.
L=$1; shift; R=("$@")
IMG=${IMG:-node:24-bookworm}; W=${W:-$HOME/share-$L}; mkdir -p "$W"; chmod 777 "$W"
say(){ echo "[r] $L | $1 | ${*:2}"; }
ms(){ local a b; a=$(date +%s%N); "$@" >/tmp/out.$$ 2>&1; local c=$?; b=$(date +%s%N); T=$(( (b-a)/1000000 )); return $c; }
ok(){ local n=$1; shift; if ms timeout 120 "$@"; then say "$n" "ok ${T}ms $(tail -c 160 /tmp/out.$$ | tr '\n' ' ')"; else say "$n" "FAIL ($?) ${T}ms $(tail -c 400 /tmp/out.$$ | tr '\n' ' ')"; fi; }
run(){ docker run "${R[@]}" "$@"; }
avail(){ sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null; awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo; }

docker info >/dev/null || { say engine "no engine answers"; exit 1; }
docker pull -q $IMG >/dev/null; docker pull -q docker:dind >/dev/null; docker pull -q nginx:alpine >/dev/null
say kernel "host $(uname -r) / in $(run --rm $IMG uname -r 2>&1 | tail -1)"
for i in 1 2 3; do ms docker run "${R[@]}" -d --name b$i $IMG sleep infinity; say "run -d" "${T}ms"; done
docker rm -f b1 b2 b3 >/dev/null 2>&1
before=$(avail); for i in 1 2 3; do run -d --name m$i $IMG sleep infinity >/dev/null 2>&1; done; sleep 8; after=$(avail)
say "memory of 3 idle" "$((before-after))MB in all, as the host sees it"
docker rm -f m1 m2 m3 >/dev/null 2>&1

echo seed > "$W/seed"; python3 - "$W/s.sock" <<'P' &
import socket,sys,os
p=sys.argv[1]
if os.path.exists(p): os.unlink(p)
s=socket.socket(socket.AF_UNIX); s.bind(p); os.chmod(p,0o777); s.listen(5)
while True:
    c,_=s.accept(); c.sendall(b"from-host\n"); c.close()
P
SP=$!; sleep 1
docker network create n-$L >/dev/null 2>&1; docker network create n2-$L >/dev/null 2>&1
ok "run full" docker run "${R[@]}" -d --init --name box --network n-$L -p 127.0.0.1::8000 --restart unless-stopped -v "$W:/w" -v "$W/seed:/etc/seedfile:ro" -v vol-$L:/vol --tmpfs /scratch -e A=b --label x=y --security-opt no-new-privileges $IMG sleep infinity
ok "exec" docker exec box true
for i in 1 2 3; do ms docker exec box true; say "exec latency" "${T}ms"; done
head -c 20000000 /dev/urandom > /tmp/blob; ms bash -c 'docker exec -i box cat < /tmp/blob | cmp - /tmp/blob'; say "exec -i 20MB both ways" "code $? ${T}ms"
ok "exec -i 300 small frames" python3 - <<'P'
import subprocess,time
p=subprocess.Popen(["docker","exec","-i","box","cat"],stdin=-1,stdout=-1,bufsize=0); t=[]
for i in range(300):
    a=time.time(); p.stdin.write(b"%04d\n"%i); assert p.stdout.read(5)==b"%04d\n"%i; t.append(time.time()-a)
p.stdin.close(); assert p.wait(20)==0
t.sort(); print("median %.2fms p99 %.2fms"%(t[150]*1e3,t[297]*1e3))
P
ok "exec tty" script -qec "docker exec -it box sh -c 'test -t 0 && echo a terminal'" /dev/null
ok "exec user env dir" docker exec -u 1000:1000 -w /w -e Z=1 box sh -c 'id -u; pwd; echo $Z$A'
docker exec box sh -c 'exit 7'; say "exit code" "$? (want 7)"
ok "file bind" docker exec box cat /etc/seedfile
ok "socket bind" docker exec box node -e 'require("net").connect("/w/s.sock").on("data",d=>{console.log(""+d);process.exit(0)}).on("error",e=>{console.error(e.message);process.exit(1)})'
docker exec -u 1000 box sh -c 'echo hi > /w/made' ; say "made inside by 1000" "$(stat -c '%u:%g %a' "$W/made" 2>&1)"
docker exec box sh -c 'echo root > /w/rootmade'; say "made inside by root" "$(stat -c '%u:%g' "$W/rootmade" 2>&1)"
echo edited > "$W/live"; ok "host edit seen" docker exec box grep edited /w/live
cat > "$W/watch.js" <<'J'
const fs=require("fs");const s=[];fs.watch("/w",(e,f)=>s.push(e+":"+f));console.log("ready");setTimeout(()=>{console.log("saw",s.join(" ")||"nothing");process.exit(0)},6000)
J
echo a > "$W/watched"; docker exec box node /w/watch.js > /tmp/ev & until grep -q ready /tmp/ev 2>/dev/null; do sleep 0.2; done; sleep 0.5
echo x >> "$W/watched"; echo y > "$W/.t"; mv "$W/.t" "$W/renamed"; wait $!; say "file watcher, host edits" "$(tail -n 1 /tmp/ev)"; rm -f /tmp/ev
docker exec -d box node -e 'require("http").createServer((q,s)=>s.end("web")).listen(8000)'; sleep 2
P=$(docker port box 8000/tcp | head -1); ok "published port" curl -sf --retry 8 --retry-connrefused --retry-delay 1 "http://$P"
run -d --name svc --network n-$L --network-alias db nginx:alpine >/dev/null 2>&1; docker run --runtime runc -d --name svcrunc --network n-$L --network-alias dbrunc nginx:alpine >/dev/null 2>&1; sleep 3
ok "service by alias" docker exec box curl -sf -o /dev/null -w '%{http_code}' http://db
ok "service under runc by alias" docker exec box curl -sf -o /dev/null -w '%{http_code}' http://dbrunc
run -d --name late --network n2-$L --network-alias late nginx:alpine >/dev/null 2>&1; ok "network connect after start" docker network connect n2-$L box; sleep 2
ok "reaches the late network" docker exec box curl -sf -m 10 -o /dev/null -w '%{http_code}' http://late
ok "internet, as docker sets it" docker exec box curl -sf -m 20 -o /dev/null -w '%{http_code}' https://registry.npmjs.org/left-pad
ok "top" docker top box
ok "ps in" docker exec box ps -eo pid,ppid,args
ok "stats" docker stats --no-stream --format '{{.CPUPerc}} {{.MemUsage}}' box
ok "cp in" docker cp /etc/hostname box:/tmp/h
ok "cp out" docker cp box:/etc/hostname /tmp/h-$L
docker exec box sh -c 'echo kept > /root/kept; echo v > /vol/v'
ok "stop" docker stop -t 10 box; ok "start" docker start box
ok "files kept over stop" docker exec box cat /root/kept /vol/v
ok "port after start" sh -c 'docker exec -d box node -e "require(\"http\").createServer((q,s)=>s.end(\"web\")).listen(8000)"; sleep 2; curl -sf --retry 8 --retry-connrefused --retry-delay 1 http://$(docker port box 8000/tcp | head -1)'
ok "inspect state" docker inspect -f '{{.State.Status}} {{.HostConfig.Runtime}}' box
docker rm -f svc svcrunc late >/dev/null 2>&1

[[ $L == kata* ]] && docker exec box sh -c 'echo nameserver 1.1.1.1 > /etc/resolv.conf'
ok "internet, after the dns fix" docker exec box curl -sf -m 20 -o /dev/null -w '%{http_code}' https://registry.npmjs.org/left-pad
docker exec box git config --global --add safe.directory '*'
rss(){ ps -eo rss,args | grep -E "[q]emu-system|[v]irtiofsd|[s]him-kata|limactl [h]ostagent" | awk '{s+=$1} END {print int(s/1024) "MB over " NR " processes"}'; }
say "host processes before work" "$(rss)"
speed(){ docker exec -w "$1" box sh -c '
 t(){ a=$(date +%s%N); "$@" >/dev/null 2>&1; c=$?; b=$(date +%s%N); echo "$(( (b-a)/1000000 ))ms(code $c)"; }
 mkdir -p sp && cd sp && rm -rf * && echo "{\"name\":\"x\",\"version\":\"1.0.0\"}" > package.json
 echo "npm i $(t npm i --no-audit --no-fund typescript webpack webpack-cli eslint jest vite react react-dom next)"
 echo "files $(find . -type f | wc -l)"
 echo "stat all $(t sh -c "find . -type f -printf %s >/dev/null")"
 echo "read all $(t sh -c "find . -type f -print0 | xargs -0 cat")"
 echo "git add $(t sh -c "git init -q . && git add -f -A")"
 echo "git status $(t git status --short)"
 echo "rm $(t rm -rf node_modules .git)"' 2>&1 | tr '\n' ';'; }
say "speed bind" "$(speed /w)"; say "speed own disk" "$(speed /root)"
sleep 20; say "host processes after work" "$(rss)"
docker rm -f box >/dev/null 2>&1
ok "privileged docker in docker" sh -c "docker run ${R[*]} -d --privileged --name dind -e DOCKER_TLS_CERTDIR= docker:dind >/dev/null && for i in \$(seq 30); do timeout 20 docker exec dind docker info >/dev/null 2>&1 && break; sleep 1; done; docker exec dind docker info -f '{{.Driver}}' && docker exec dind docker run --rm alpine echo nested"
docker rm -f dind >/dev/null 2>&1
ok "memory limit" docker run "${R[@]}" --rm --memory 1g --cpus 2 $IMG sh -c 'nproc; free -m | sed -n 2p'
ok "no limit" docker run "${R[@]}" --rm $IMG sh -c 'nproc; free -m | sed -n 2p'
ok "no capabilities" docker run "${R[@]}" --rm --cap-drop ALL $IMG sh -c 'echo caps; grep CapEff /proc/self/status'
ok "run --rm x5 at once" sh -c "for i in 1 2 3 4 5; do docker run ${R[*]} --rm $IMG true & done; wait"
kill $SP; docker ps -aq | xargs -r docker rm -f >/dev/null 2>&1; true
```

### `vm/deep.sh`

```sh
#!/bin/bash
# deep.sh <label> [docker run flags]: the objections to each provider, one by one.
L=$1; shift; R=("$@"); W=$HOME/deep-$L; mkdir -p $W/p; cd $W
say(){ echo "[r] $L | $1 | ${*:2}"; }
run(){ docker run "${R[@]}" "$@"; }
docker pull -q node:24-bookworm >/dev/null; docker pull -q nginx:alpine >/dev/null; docker pull -q alpine >/dev/null
for ro in :ro ""; do echo real > p/.env; echo mask > m; got=$(run --rm -v $W/p:/w -v $W/m:/w/.env$ro alpine cat /w/.env 2>&1 | tail -1); say "nested file bind '$ro'" "inside [$got] host file [$(cat p/.env)] mask [$(cat m)]"; done
mkdir -p d; echo x > d/f; got=$(run --rm -v $W/p:/w -v $W/d:/w/dir alpine cat /w/dir/f 2>&1|tail -1); say "nested dir bind" "[$got] host [$(cat d/f)]"
echo one > single; run --rm -v $W/single:/etc/one alpine sh -c 'echo two > /etc/one'; say "write to file bind" "host [$(cat single)]"
run -d --init --name kk node:24-bookworm sleep 1d >/dev/null
timeout 2 docker exec -i kk sleep 600 </dev/null; timeout 15 docker exec kk true; a=$?; timeout 15 docker inspect kk >/dev/null; say "after an exec cut short" "exec $a inspect $? (0 wanted)"
n=0; for i in $(seq 30); do o=$(timeout 20 docker exec -i kk sh -c 'for i in 1 2 3 4; do echo $i; sleep 0.1; done' </dev/null | wc -l); [ "$o" = 4 ] && n=$((n+1)); done; say "exec -i, stdin closed: all output" "$n of 30"
n=0; for i in $(seq 30); do o=$(head -c 300000 /dev/urandom | tee f | timeout 20 docker exec -i kk sha256sum); [ "${o%% *}" = "$(sha256sum < f | cut -d' ' -f1)" ] && n=$((n+1)); done; say "exec -i, short input whole" "$n of 30"
cat > bridge.py <<'P'
import subprocess,threading,time
bad=[]; n=[0]; end=time.time()+150
def bridge():
    p=subprocess.Popen(["docker","exec","-i","kk","cat"],stdin=-1,stdout=-1,bufsize=0); i=0
    while time.time()<end:
        m=(b"%07d"%i)*(1+i%900)+b"\n"; p.stdin.write(m); got=b""
        while len(got)<len(m):
            r=p.stdout.read(len(m)-len(got))
            if not r: bad.append("bridge ended at %d"%i); return
            got+=r
        if got!=m: bad.append("garbled")
        i+=1
    p.stdin.close(); p.wait(20); n.append(i)
def execs(k):
    while time.time()<end:
        r=subprocess.run(["docker","exec","kk","sh","-c","echo %d"%k],capture_output=True,timeout=60)
        n[0]+=1
        if r.stdout!=b"%d\n"%k: bad.append("exec %r %r"%(r.stdout,r.stderr[-90:]))
t=[threading.Thread(target=bridge)]+[threading.Thread(target=execs,args=(k,)) for k in range(4)]
[x.start() for x in t]; [x.join() for x in t]; print("frames",n[1:],"execs",n[0],"bad",len(bad),bad[:3])
P
say "bridge 150s with parallel execs" "$(timeout 260 python3 bridge.py 2>&1 | tail -1) code $?"
n=0; s=$(date +%s); for i in $(seq 25); do docker stop -t 3 kk >/dev/null 2>/tmp/e && docker start kk >/dev/null 2>>/tmp/e && [ "$(timeout 20 docker exec kk sh -c 'echo x >> /root/kept; wc -l < /root/kept')" = $i ] && n=$((n+1)) || { cat /tmp/e; }; done; say "stop and start, files kept" "$n of 25 in $(( $(date +%s)-s ))s"
docker network create a-$L >/dev/null; docker network create b-$L >/dev/null
docker run --runtime runc -d --network a-$L --network-alias db --name ss nginx:alpine >/dev/null
run -d --network a-$L --network b-$L --name nn node:24-bookworm sleep 1d >/dev/null; sleep 2
say "two networks at run" "$(docker exec nn sh -c 'ls /sys/class/net | tr "\n" " "') resolv [$(docker exec nn cat /etc/resolv.conf | grep -v '^#' | tr '\n' ' ')]"
IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' ss)
say "service by ip" "$(docker exec nn curl -s -m 8 -o /dev/null -w '%{http_code}' http://$IP)"; say "service by alias" "$(docker exec nn curl -s -m 8 -o /dev/null -w '%{http_code}' http://db)"
docker exec nn sh -c "echo '$IP db' >> /etc/hosts; echo nameserver 1.1.1.1 > /etc/resolv.conf"; say "after rewriting hosts and resolv.conf" "alias $(docker exec nn curl -s -m 8 -o /dev/null -w '%{http_code}' http://db) outside $(docker exec nn curl -s -m 15 -o /dev/null -w '%{http_code}' https://registry.npmjs.org/left-pad)"
for sig in TERM KILL; do run -d --name zz node:24-bookworm sh -c 'trap "exit 5" TERM; while :; do sleep 0.1; done' >/dev/null; sleep 1; docker kill -s $sig zz >/dev/null; say "signal $sig" "code $(timeout 20 docker wait zz)"; docker rm -f zz >/dev/null; done
docker pause kk >/dev/null 2>&1 && docker unpause kk >/dev/null 2>&1; say pause "code $?"
if [[ $L == lima* ]]; then limactl shell one sudo systemctl restart docker; else sudo systemctl restart docker; fi; sleep 6; say "docker restarted: box after start" "$(docker start kk >/dev/null 2>&1; timeout 20 docker exec kk cat /root/kept 2>&1 | wc -l) lines"
run -d --privileged --name dd -v dv-$L:/var/lib/docker -e DOCKER_TLS_CERTDIR= docker:dind >/dev/null 2>/tmp/e || cat /tmp/e; for i in $(seq 30); do timeout 20 docker exec dd docker info >/dev/null 2>&1 && break; sleep 1; done
say "docker in docker" "$(timeout 20 docker exec dd docker info -f '{{.Driver}}' 2>&1 | tail -1) $(timeout 90 docker exec dd docker run --rm alpine echo nested 2>&1 | tail -1)"
docker rm -f dd >/dev/null 2>&1
say "4 cpus 8g" "$(run --rm --cpus 4 --memory 8g node:24-bookworm sh -c 'nproc; free -m | sed -n 2p' | tr '\n' ' ')"
docker ps -aq | xargs -r docker rm -f >/dev/null 2>&1; true
```

### `vm/hang.sh`

```sh
#!/bin/bash
# hang.sh <label> [docker run flags]: what an exec does when its container goes away.
L=$1; shift; docker pull -q alpine >/dev/null
cat > /tmp/hang.py <<'P'
import subprocess as s,sys,time,collections
L=sys.argv[1]; R=sys.argv[2:]
def sh(a,t=25,**k):
    b=time.time()
    try: r=s.run(a,capture_output=True,timeout=t,**k); return r.returncode,time.time()-b,r.stderr[-160:]
    except s.TimeoutExpired: return "HANG",time.time()-b,b""
def up(script):
    sh(["docker","rm","-f","hh"]); return sh(["docker","run",*R,"-d","--name","hh","alpine","sh","-c",script],60)
def say(what,d,n): print("[r] %s | %s | %s of %d"%(L,what,dict(d),n),flush=True)
def after(d):
    for name,a in (("inspect",["inspect","hh"]),("ps",["ps","-a"]),("rm",["rm","-f","hh"])):
        if sh(["docker",*a])[0]!=0: d["then %s failed or hung"%name]+=1
N=25; T=time.time()
def bridge(what,end,sig=None):
    d=collections.Counter(); slow=0
    for i in range(N):
        if time.time()-T>1500: break
        up("sleep 3" if end is None else "sleep 600")
        p=s.Popen(["docker","exec","-i","hh","cat"],stdin=s.PIPE,stdout=s.PIPE,stderr=s.PIPE)
        p.stdin.write(b"x\n"); p.stdin.flush(); p.stdout.readline()
        if end: 
            r=sh(["docker",*end,"hh"]); d["%s -> %s"%(end[0],r[0])]+=1
        b=time.time()
        try: p.wait(25); d["open exec ended"]+=1; slow=max(slow,time.time()-b)
        except s.TimeoutExpired: p.kill(); d["OPEN EXEC HANGS"]+=1
        after(d)
    d["slowest end s"]=round(slow,1); say(what,d,i+1)
bridge("open exec, docker stop",["stop","-t","2"])
bridge("open exec, docker kill",["kill"])
bridge("open exec, container ends itself",None)
d=collections.Counter()
for i in range(N):
    if time.time()-T>1500: break
    up("sleep %.2f"%(0.3+i*0.06)); k=0
    for j in range(40):
        r=sh(["docker","exec","hh","true"])
        if r[0]=="HANG": d["EXEC HANGS"]+=1; break
        if r[0]!=0: d["exec refused"]+=1; break
        k+=1
    after(d)
say("new execs while it ends itself",d,i+1)
d=collections.Counter()
for i in range(N):
    if time.time()-T>1700: break
    up("sleep %.2f"%(0.5+i*0.05)); ps=[s.Popen(["docker","exec","hh","sleep","0.%d"%(j+1)],stdout=-3,stderr=-3) for j in range(6)]
    for p in ps:
        try: p.wait(25); d["ended"]+=1
        except s.TimeoutExpired: p.kill(); d["EXEC HANGS"]+=1
    after(d)
say("6 execs at once while it ends itself",d,i+1)
P
timeout 2400 python3 /tmp/hang.py "$L" "$@"
echo "[r] $L | left behind | $(ps -eo args | grep -cE '[q]emu-system-x86_64.*sandbox|[s]him-kata') processes"
```
