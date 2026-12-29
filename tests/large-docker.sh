#!/bin/bash
# A server with btrfs storage and as many containers as the one that hung on 2026-12-29.
# Only for a throwaway CI machine: it replaces /var/lib/docker.
set -euo pipefail
[[ ${CI:-} == true && $EUID -eq 0 ]] || { echo "only for CI, as root"; exit 1; }
bin=$(realpath "$1"); work=$(mktemp -d); sock=$work/run.sock; count=79
mkdir -p "$work/emhttp" "$work/data"
fail() { echo "FAILED: $*"; echo "--- daemon log"; cat "$work/log"; exit 1; }
ask() { printf '%s\n' "$1" | timeout 20 socat -t20 - "UNIX-CONNECT:$sock"; }
is() { jq -e "$1" >/dev/null <<<"$(ask 'GET /docker')"; }
milliseconds() { local t; t=$(date +%s%N); "$@" >/dev/null; echo $((($(date +%s%N) - t) / 1000000)); }
# Processor time a process has used, in seconds.
busy() { awk -v hz="$(getconf CLK_TCK)" '{sub(/.*\) /, ""); print int(($12 + $13) / hz)}' "/proc/$1/stat"; }
# The longest `docker ps` takes during so many seconds.
slowest_answer() {
  local end=$((SECONDS + $1)) worst=0 t
  while ((SECONDS < end)); do t=$(milliseconds docker ps); ((t <= worst)) || worst=$t; sleep 0.5; done
  echo "$worst"
}

echo "=== Docker on btrfs with $count containers"
systemctl stop docker.socket docker
truncate -s 30G /docker.img; mkfs.btrfs -q /docker.img
mount -o loop,noatime /docker.img /var/lib/docker
echo '{"exec-opts":["native.cgroupdriver=cgroupfs"],"storage-driver":"btrfs","features":{"containerd-snapshotter":false}}' > /etc/docker/daemon.json
systemctl start docker
[[ $(docker info -f '{{.Driver}}') == btrfs ]] || fail "Docker does not use btrfs"
docker pull -q python:3.13
seq $count | xargs -P 4 -I{} docker run -d --name c{} python:3.13 sleep infinity >/dev/null
docker exec c5 sh -c 'mkdir /download && head -c 260M /dev/urandom > /download/big.bin'
[[ $(docker ps -q | wc -l) == "$count" ]] || fail "not all containers run"
dockerd=$(pidof dockerd)

printf 'fsState="Started"\nmdState="STARTED"\nmdResync="0"\nmdResyncPos="0"\n' > "$work/emhttp/var.ini"
: > "$work/emhttp/disks.ini"; : > "$work/emhttp/shares.ini"

echo "=== starting must not make Docker work"
sync; echo 3 > /proc/sys/vm/drop_caches; sleep 5
before=$(busy "$dockerd")
"$bin" --data "$work/data" --socket "$sock" --emhttp "$work/emhttp" 2>"$work/log" & pid=$!
worst=$(slowest_answer 130)
used=$(($(busy "$dockerd") - before))
echo "in 130 s: Docker used $used s of processor time, the slowest 'docker ps' took $worst ms, Usage Lens used $(busy $pid) s"
is "(.containers | length) == $count and .measured == 0 and .measuring == null" || fail "wrong state after the start"
((used <= 25)) || fail "Docker was kept busy"
((worst <= 2000)) || fail "Docker answered slowly"
((3 * $(busy $pid) <= 130)) || fail "Usage Lens is too busy itself"

echo "=== measuring on request: Docker keeps answering, the culprit is found, and it can be stopped"
ask 'POST /docker' >/dev/null
worst=$(slowest_answer 40)
echo "while measuring, the slowest 'docker ps' took $worst ms; $(ask 'GET /docker' | jq -c .measuring) done"
is '.slow and .measuring[0] > 0' || fail "does not measure, or not one at a time"
((worst <= 5000)) || fail "Docker answered slowly while measuring"
ask 'POST /docker?stop=1' >/dev/null
for ((i = 0; i < 60; i++)); do is '.measuring == null' && break; sleep 1; done
is '.measuring == null and .measured == 0 and ([.containers[] | select(.layer_bytes != null)] | length) > 0' || fail "did not stop, or lost what it knew"
echo "stopped after $i s"
ask 'POST /docker' >/dev/null
for ((i = 0; i < 1200; i++)); do is '.measured > 0' && break; sleep 1; done
is '.measured > 0 and .measure_error == null' || { ask 'GET /docker' | jq '{measuring, measure_error, offline}'; fail "did not finish"; }
echo "all $count containers measured in $i s"
is '[.containers[] | select(.name == "c5") | .layer_bytes > 260000000] == [true]' || fail "missed the large container"
is '[.layers[][] | select(.path == "/download" and .bytes > 260000000)] | length == 1' || fail "did not say where the data is"
is '.usage.layers_bytes > 500000000 and .volumes_measured > 0' || fail "no image sizes"

echo "=== for comparison: what version 2026.12.28 asked for when it started"
echo 3 > /proc/sys/vm/drop_caches
began=$SECONDS; before=$(busy "$dockerd")
curl -s --unix-socket /var/run/docker.sock 'http://d/containers/json?all=1&size=1' -o /dev/null & old=$!
worst=$(slowest_answer 20)
wait $old
echo "one of its two requests: $((SECONDS - began)) s, $(($(busy "$dockerd") - before)) s of processor time, slowest 'docker ps' $worst ms"
kill -TERM $pid; wait $pid || fail "bad exit code"
echo; echo "ALL PASSED"
