#!/bin/bash
# A server with btrfs storage and as many containers as the one that hung on 2026-12-29.
# Only for a throwaway CI machine: it replaces /var/lib/docker.
# usage: large-docker.sh BINARY btrfs|containerd
# Not covered: containers that work through user shares, because that needs Unraid itself.
set -euo pipefail
[[ ${CI:-} == true && $EUID -eq 0 ]] || { echo "only for CI, as root"; exit 1; }
bin=$(realpath "$1"); work=$(mktemp -d); sock=$work/run.sock; count=79 storage=$2
mkdir -p "$work/emhttp" "$work/data"
fail() { echo "FAILED: $*"; echo "--- daemon log"; cat "$work/log"; exit 1; }
ask() { printf '%s\n' "$1" | timeout 20 socat -t20 - "UNIX-CONNECT:$sock"; }
is() { jq -e "$1" >/dev/null <<<"$(ask 'GET /docker')"; }
# Processor time a process has used, in hundredths of a second.
ticks() { awk '{sub(/.*\) /, ""); print $12 + $13}' "/proc/$1/stat"; }
[[ $(getconf CLK_TCK) == 100 ]] || fail "unexpected clock"
# Asks Docker for its containers again and again. Every answer must be right and in time:
# a failed command must not look like a quick one.
probe() { # seconds; sets `worst` and `load`, Docker's processor time in thousandths of a core
  local end=$((SECONDS + $1)) began before t
  worst=0 began=$(date +%s%N) before=$(ticks "$dockerd")
  while ((SECONDS < end)); do
    t=$(date +%s%N)
    [[ $(timeout 20 docker ps -q | wc -l) == "$count" ]] || fail "Docker did not answer in 20 s, or not correctly"
    t=$((($(date +%s%N) - t) / 1000000)); ((t <= worst)) || worst=$t
    sleep 0.5
  done
  load=$((($(ticks "$dockerd") - before) * 1000 * 10000000 / ($(date +%s%N) - began)))
}

echo "=== Docker with $storage storage and $count containers"
systemctl stop docker.socket docker
truncate -s 30G /docker.img; mkfs.btrfs -q /docker.img
mount -o loop,noatime /docker.img /var/lib/docker
if [[ $storage == btrfs ]]; then
  options='"storage-driver":"btrfs","features":{"containerd-snapshotter":false}'
else
  options='"features":{"containerd-snapshotter":true}'
fi
echo "{\"exec-opts\":[\"native.cgroupdriver=cgroupfs\"],$options}" > /etc/docker/daemon.json
systemctl start docker
docker info -f '{{.ServerVersion}} {{.Driver}} {{.DriverStatus}}'
expected=$([[ $storage == btrfs ]] && echo btrfs || echo overlayfs)
[[ $(docker info -f '{{.Driver}}') == "$expected" ]] || fail "Docker does not use $expected"
docker pull -q python:3.13
seq $count | xargs -P 4 -I{} docker run -d --name c{} python:3.13 sleep infinity >/dev/null
docker exec c5 sh -c 'mkdir /download && head -c 260M /dev/urandom > /download/big.bin; mkdir -p /srv/a_folder_with_a_long_name && cd /srv/a_folder_with_a_long_name && seq 1 150000 | xargs touch'
[[ $(docker ps -q | wc -l) == "$count" ]] || fail "not all containers run"
dockerd=$(pidof dockerd)

echo "=== a disk with many files, for the first folder scan"
truncate -s 2G /disk1.img; mkfs.btrfs -q /disk1.img; mkdir -p /mnt/disk1; mount -o loop,noatime /disk1.img /mnt/disk1
docker cp -q c1:/usr /mnt/disk1/share; find /mnt/disk1 | wc -l
printf 'fsState="Started"\nmdState="STARTED"\nmdResync="0"\nmdResyncPos="0"\n' > "$work/emhttp/var.ini"
printf '["disk1"]\nname="disk1"\nid="TEST"\ndevice="%s"\ntype="Data"\nstatus="DISK_OK"\nspundown="0"\nfsStatus="Mounted"\nfsType="btrfs"\nfsMountpoint="/mnt/disk1"\nfsSize="2000000"\nfsFree="1000000"\nrotational="1"\n' "$(basename "$(findmnt -no SOURCE /mnt/disk1)")" > "$work/emhttp/disks.ini"
: > "$work/emhttp/shares.ini"

echo "=== starting must not make Docker work, neither at once nor when the first sizes and scans are due"
empty_caches() { sync; echo 3 > /proc/sys/vm/drop_caches; sleep 3; }
empty_caches; probe 60; alone=$load
echo "without Usage Lens: Docker uses $alone/1000 of a core, slowest answer $worst ms"
empty_caches
# The same limits as rc.usagelens sets, so that this also shows that they are enough.
group=/sys/fs/cgroup/usagelens.0123456789; mkdir $group
echo "50000 100000" > $group/cpu.max; echo 536870912 > $group/memory.max; echo 24 > $group/pids.max; echo 1 > $group/memory.oom.group; echo 10 > $group/cpu.weight
bash -c "echo \$\$ > $group/cgroup.procs || exit; ulimit -v 1048576; exec \"\$@\"" - "$bin" --data "$work/data" --socket "$sock" --emhttp "$work/emhttp" 2>"$work/log" & pid=$!
for seconds in 60 690; do # sizes are due after 600 s
  own=$(ticks $pid); probe $seconds
  echo "$seconds s with Usage Lens: Docker uses $load/1000 of a core, slowest answer $worst ms; Usage Lens itself $((($(ticks $pid) - own) * 10 / seconds))/1000"
  ((load <= alone * 3 / 2 + 30)) || fail "Docker was kept busy"
  ((worst <= 2000)) || fail "Docker answered slowly"
  ((($(ticks $pid) - own) * 10 / seconds <= 50)) || fail "Usage Lens is too busy itself"
done
[[ $(ask 'GET /status' | jq .limited) == true ]] || fail "it runs without limits, so this does not show that they are enough"
is "(.containers | length) == $count and .measured == 0 and .job == \"idle\" and .measure_error == null" || fail "wrong state after the start"
is '[.containers[] | select(.layer_bytes != null)] == []' || fail "measured containers unasked"
is '(.logs | length) > 0' || fail "the first sizes were not due yet, so this tested nothing"
[[ $storage != btrfs ]] || is '.usage.layers_bytes > 500000000' || fail "no image sizes"
[[ $(ask 'GET /status' | jq '.scans.disk1.files') -gt 10000 ]] || fail "the disk was not scanned, so this tested nothing"

echo "=== measuring on request: Docker keeps answering, the culprit is found, and it can be stopped"
ask 'POST /docker?start=1' >/dev/null
probe 10
echo "while measuring, the slowest answer took $worst ms, Docker used $load/1000 of a core; $(ask 'GET /docker' | jq -c '[.measured, .measuring]')"
# The first one has 150,000 files, so it may take longer than that.
for ((i = 0; i < 60; i++)); do is '.measuring[0] > 0 or .measured > 0' && break; sleep 1; done
((i < 60)) || { ask 'GET /docker' | jq '{job, waiting, measuring, measure_error}'; cat /proc/loadavg; fail "does not measure"; }
echo "the first container was done after $((10 + i)) s"
((worst <= 5000)) || fail "Docker answered slowly while measuring"
if [[ $storage == btrfs ]]; then # with containerd it may be done already
  is '.job == "running"' || fail "nothing left to stop, so this would test nothing"
  ask 'POST /docker?stop=1' >/dev/null
  for ((i = 0; i < 60; i++)); do is '.job == "idle"' && break; sleep 1; done
  is '.job == "idle" and .measured == 0 and ([.containers[] | select(.layer_bytes != null)] | length | . > 0 and . < 79)' || fail "did not stop, or lost what it knew"
  echo "stopped after $i s"
fi

echo "=== a slow Docker pauses a folder scan, long before the 90 s are over"
before=$(ask 'GET /status' | jq '.scans.disk1.finished')
kill -STOP "$dockerd"; sleep 20
ask 'POST /scan' >/dev/null
for ((i = 0; i < 20; i++)); do jq -e '.scan.waiting // "" | startswith("Docker")' >/dev/null <<<"$(ask 'GET /status')" && break; sleep 1; done
kill -CONT "$dockerd"
((i < 20)) || fail "a scan does not wait for a slow Docker"
for ((i = 0; i < 60; i++)); do jq -e ".scans.disk1.finished > $before" >/dev/null <<<"$(ask 'GET /status')" && break; sleep 1; done
((i < 60)) || fail "the scan did not go on"

ask 'POST /docker?start=1' >/dev/null
for ((i = 0; i < 1200; i++)); do is '.job == "idle" and .measured > 0' && break; sleep 1; done
is '.job == "idle" and .measured > 0 and .measure_error == null and ([.containers[] | select(.layer_bytes == null)] == [])' || { ask 'GET /docker' | jq '{measuring, measure_error, offline}'; fail "did not finish"; }
echo "all $count containers measured in $i s"
grep -H . $group/{memory.peak,pids.peak,memory.events,cpu.stat} 2>/dev/null | grep -E 'peak|oom|max|throttled' || true
is '[.layers[][] | select(.path == "/srv/a_folder_with_a_long_name" and .files == 150000)] | length == 1' || fail "did not look at all files of the large container"
grep -qx "oom_kill 0" $group/memory.events || fail "too large for its memory limit"
is '[.containers[] | select(.name == "c5") | .layer_bytes > 260000000] == [true]' || fail "missed the large container"
is '[.layers[][] | select(.path == "/download" and .bytes > 260000000)] | length == 1' || fail "did not say where the data is"
is '.usage.volumes != null' || fail "no volume sizes"
if [[ $storage == btrfs ]]; then
  is '.usage.layers_bytes > 500000000' || fail "no image sizes"
else # there, one question about images can make Docker look through every container
  is '.usage.layers_bytes == null' || fail "asked containerd for image sizes"
fi

if [[ $storage == btrfs ]]; then
  echo "=== the check above would have caught version 2026.12.28, which sent this when it started"
  empty_caches
  curl -s --unix-socket /var/run/docker.sock 'http://d/containers/json?all=1&size=1' -o /dev/null & old=$!
  probe 20; echo "Docker used $load/1000 of a core, slowest answer $worst ms"
  ((load > alone * 3 / 2 + 30)) || fail "the old request is not heavy here, so this test proves nothing"
  wait $old
fi
if [[ $storage != btrfs ]]; then # there, measuring is over before Docker could be frozen
  kill -TERM $pid; wait $pid || fail "bad exit code"
  echo; echo "ALL PASSED"; exit
fi

echo "=== Docker hangs in the middle of a measurement: Usage Lens ends by itself and stays off"
since=$(ask 'GET /summary' | jq .since) # so far only in memory: the first save is due after six hours
[[ $since -gt 1700000000 && $since -lt $(($(date +%s) - 600)) ]] || fail "no history to lose: $since"
ask 'POST /docker?start=1' >/dev/null
for ((i = 0; i < 70; i++)); do is '.job == "running" and .measuring[0] > 0' && break; sleep 1; done
is '.job == "running" and .measuring[0] > 0' || fail "not measuring, so this would test nothing"
kill -STOP "$dockerd"; began=$SECONDS
while kill -0 $pid 2>/dev/null && ((SECONDS - began < 135)); do sleep 1; done
took=$((SECONDS - began)); kill -CONT "$dockerd"
! kill -0 $pid 2>/dev/null || fail "still running after $took s"
wait $pid || fail "bad exit code"
((took >= 85)) || fail "gave up after only $took s"
echo "ended after $took s"
[[ $(cat "$work/data/off-switch.txt") == "Usage Lens off switch: 1" ]] || fail "did not note why"
rm -f "$sock"
code=0; timeout -k 5 20 "$bin" --data "$work/data" --socket "$sock" --emhttp "$work/emhttp" 2>>"$work/log" || code=$?
((code == 1)) || fail "started again, or ended for another reason: $code"
rm -f "$work/data/off-switch.txt" "$sock"
"$bin" --data "$work/data" --socket "$sock" --emhttp "$work/emhttp" 2>>"$work/log" & pid=$!
for ((i = 0; i < 100; i++)); do [[ -S $sock ]] && ask 'GET /summary' >/dev/null 2>&1 && break; sleep 0.2; done
[[ $(ask 'GET /summary' | jq .since) == "$since" ]] || fail "lost the history"
kill -TERM $pid; wait $pid || fail "bad exit code"
echo; echo "ALL PASSED"
