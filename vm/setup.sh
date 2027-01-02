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
