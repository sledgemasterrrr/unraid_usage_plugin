#!/bin/bash
# End-to-end test on a throwaway Linux machine with real disks (loop devices) and real Docker.
# Never run this on a real server: it formats loop images and mounts them under /mnt.
set -euo pipefail
[[ ${CI:-} == true && $EUID -eq 0 ]] || { echo "only for CI, as root"; exit 1; }
bin=$(realpath "$1"); work=$(mktemp -d)
emhttp=$work/emhttp; data=$work/data; sock=$work/run.sock
mkdir -p "$emhttp" "$data"
step() { echo; echo "=== $*"; }
fail() { echo "FAILED: $*"; echo "--- daemon log"; cat "$work/log"; exit 1; }
ask() { printf '%s\n' "$1" | timeout 20 socat -t20 - "UNIX-CONNECT:$sock"; }
check() { # description, jq filter, json
  jq -e "$2" >/dev/null <<<"$3" || { jq . <<<"$3" | head -150; fail "$1"; }
  echo "ok: $1"
}
wait_for() { # seconds, description, request, jq filter
  for ((i = 0; i < $1; i++)); do
    reply=$(ask "$3") && jq -e "$4" >/dev/null 2>&1 <<<"$reply" && { echo "ok: $2 (${i}s)"; return; }
    sleep 1
  done
  jq . <<<"$reply" | head -150; fail "$2"
}

step "two real filesystems, laid out like Unraid"
for d in disk1:xfs cache:btrfs; do
  name=${d%:*}
  truncate -s 1500M "$work/$name.img"
  mkfs."${d#*:}" -q "$work/$name.img"
  mkdir -p "/mnt/$name"
  mount -o loop,noatime "$work/$name.img" "/mnt/$name"
done
# Seconds, then a command that must stop succeeding by then.
ends_within() { local i; for ((i = $1 * 5; i > 0; i--)); do "${@:2}" >/dev/null 2>&1 || return 0; sleep 0.2; done; return 1; }
loop_of() { basename "$(findmnt -no SOURCE "$1")"; }
mkdir -p /mnt/disk1/media/tv /mnt/cache/appdata/app "/mnt/disk1/we ird"
btrfs -q subvolume create /mnt/cache/domains
fallocate -l 300M /mnt/disk1/media/tv/show.mkv
fallocate -l 150M /mnt/cache/domains/vm.img
head -c 1M /dev/urandom | tee /mnt/disk1/media/real.bin > /mnt/cache/appdata/app/real.bin
truncate -s 20G /mnt/disk1/media/sparse.img
printf 'x' > "/mnt/disk1/we ird/<img src=x onerror=alert(1)>.txt"
printf 'x' > "$(printf '/mnt/disk1/media/bad\xff\nname')"
cat > "$emhttp/disks.ini" <<INI
["parity"]
name="parity"
device="sdz"
type="Parity"
status="DISK_OK"
["disk1"]
name="disk1"
id="TESTDISK_AAA"
device="$(loop_of /mnt/disk1)"
type="Data"
status="DISK_OK"
spundown="0"
fsStatus="Mounted"
fsType="xfs"
fsMountpoint="/mnt/disk1"
fsSize="1500000"
fsFree="1000000"
rotational="1"
["cache"]
name="cache"
id="TESTDISK_BBB"
device="$(loop_of /mnt/cache)"
type="Cache"
status="DISK_OK"
spundown="0"
fsStatus="Mounted"
fsType="btrfs"
fsMountpoint="/mnt/cache"
fsSize="1500000"
fsFree="1200000"
rotational="0"
INI
printf 'fsState="Started"\nmdState="STARTED"\nmdResync="0"\nmdResyncPos="0"\n' > "$emhttp/var.ini"
printf '["media"]\nname="media"\nuseCache="no"\ncachePool=""\n["appdata"]\nname="appdata"\nuseCache="only"\ncachePool="cache"\n' > "$emhttp/shares.ini"

step "containers: one healthy, one writing to a path that is almost its mapping"
docker pull -q alpine:3 >/dev/null
docker run -d --name good -v /mnt/cache/appdata/app:/config alpine:3 sleep infinity >/dev/null
docker run -d --name lost -v /mnt/disk1/media:/downloads alpine:3 \
  sh -c 'mkdir -p /download && dd if=/dev/urandom of=/download/big.bin bs=1M count=260 && sleep infinity' >/dev/null
docker run -d --name ram -v /mnt/nopool/appdata:/config alpine:3 sleep infinity >/dev/null
for _ in {1..60}; do docker exec lost sh -c '[ $(stat -c %s /download/big.bin) -ge 272629760 ]' 2>/dev/null && break; sleep 1; done
containers_before=$(docker ps -aq --no-trunc | sort | sha256sum)
# Names, sizes, owners and all times, so even a changed access time is noticed.
fingerprint() { find /mnt/disk1 /mnt/cache -printf '%p %s %m %U %T@ %C@ %A@ %i\n' | sort | sha256sum; }

step "start"
echo 'MIN_FILE_MB="100"' > "$data/usagelens.cfg"
start() { "$bin" --data "$data" --socket "$sock" --emhttp "$emhttp" 2> >(cat >>"$work/log") & pid=$!; }
# Hand over a writable file and a folder on a disk, as a careless caller might.
echo precious > /mnt/disk1/handed-over
before=$(fingerprint)
exec 7>>/mnt/disk1/handed-over 8</mnt/disk1; start; exec 7>&- 8<&-
for _ in {1..50}; do [[ -S $sock ]] && ask 'GET /status' >/dev/null 2>&1 && break; sleep 0.2; done
check "answers and reports the lock" '.locked == true' "$(ask 'GET /status')"

step "all three processes are locked down"
mapfile -t brokers < <(pgrep -P $pid -x usagelensd) # its other child is the shell that copies the log
[[ ${#brokers[@]} == 2 ]] || fail "expected two brokers, found: ${brokers[*]}"
for p in $pid "${brokers[@]}"; do
  grep -E '^(Uid|CapEff|CapBnd|Seccomp|NoNewPrivs):' "/proc/$p/status"
  [[ $(awk '/^Seccomp:/{print $2}' "/proc/$p/status") == 2 ]] || fail "no seccomp on $p"
  [[ $(awk '/^NoNewPrivs:/{print $2}' "/proc/$p/status") == 1 ]] || fail "no_new_privs missing on $p"
  [[ $(awk '/^Uid:/{print $2$3$4$5}' "/proc/$p/status") != *0000* ]] || fail "$p is root"
done
[[ $(awk '/^CapEff:/{print $2}' /proc/$pid/status) == 0000000000080004 ]] || fail "unexpected daemon capabilities"
for p in "${brokers[@]}"; do
  [[ $(awk '/^CapEff:/{print $2}' "/proc/$p/status") == 0000000000000000 ]] || fail "broker has capabilities"
  # Standard streams and its one connection to the daemon, not the other broker's.
  # While it asks Docker, there is one more for a moment.
  holds_more() { [[ $(find "/proc/$p/fd" -type l | wc -l) != 4 ]]; }
  ends_within 5 holds_more || { ls -l "/proc/$p/fd"; fail "broker holds something it should not"; }
done
for t in "/proc/$pid/task/"*; do grep -q '^Seccomp:.*2' "$t/status" || fail "thread without seccomp"; done

kept=$(find "/proc/$pid/fd" "${brokers[@]/#//proc/}" -path '*/fd/*' -lname '/mnt/*' 2>/dev/null || true)
[[ -z $kept ]] || fail "kept a file it was handed: $kept"
ls -l "/proc/$pid/fd"

echo "stderr" > /mnt/disk1/handed-over
before=$(fingerprint)
"$bin" --data "$work/nothing" 2>>/mnt/disk1/handed-over && fail "started without a data folder"
"$bin" --typo 2>>/mnt/disk1/handed-over && fail "accepted a wrong argument"
[[ $(fingerprint) == "$before" ]] || fail "wrote messages into a file on a disk"

step "folder scan and search"
wait_for 60 "sees both disks" 'GET /status' '.storage.disks | length == 2'
ask 'POST /scan' >/dev/null
wait_for 60 "both disks scanned" 'GET /status' '.scans | length == 2'
files=$(ask 'GET /files?min=100000000')
check "finds the big files, including inside a btrfs subvolume" '[.files[].path] | contains(["media/tv/show.mkv","domains/vm.img","media/sparse.img"])' "$files"
check "knows a sparse file is not really 20 GB" '.files[] | select(.path == "media/sparse.img") | .allocated < 1000000' "$files"
check "threshold works" '.count == 1' "$(ask 'GET /files?min=10000000000')"
check "folder sizes" '.entries[] | select(.name == "media") | .bytes >= 314572800' "$(ask 'GET /tree?path=')"

step "docker checks"
[[ $(ask 'POST /docker') == *reload* && $(ask 'GET /docker' | jq -r .job) == idle ]] || fail "a page from before an update can start measuring"
ask 'POST /docker?start=1' >/dev/null
wait_for 120 "sizes measured" 'GET /docker' '.measured > 0 and .job == "idle" and .measure_error == null'
docker_reply=$(ask 'GET /docker')
check "lists every container" '[.containers[].name] | contains(["good","lost","ram"])' "$docker_reply"
wait_for 90 "finds the wrong path" 'GET /docker' '[.findings[] | select(.container == "lost" and .rule == "path-near-miss")] | length == 1'
wait_for 5 "finds data going to RAM" 'GET /docker' '[.findings[] | select(.container == "ram" and .rule == "host-path-ram")] | length == 1'
check "leaves the healthy container alone" '[.findings[] | select(.container == "good")] | length == 0' "$(ask 'GET /docker')"

step "not one file, time stamp or container changed"
[[ $(fingerprint) == "$before" ]] || fail "something on the disks changed"
[[ $(docker ps -aq --no-trunc | sort | sha256sum) == "$containers_before" ]] || fail "containers changed"
echo "ok: disks are byte-for-byte as before"

step "searching and measuring read nothing from the disks"
# With empty caches, anything the daemon looked up on a disk would show here.
sectors_read() { awk '{print $3}' "/sys/block/$(loop_of /mnt/disk1)/stat" "/sys/block/$(loop_of /mnt/cache)/stat" | paste -sd ' '; }
sync; echo 3 > /proc/sys/vm/drop_caches; sleep 1
reads_idle=$(sectors_read)
for f in /mnt/disk1/media/real.bin /mnt/cache/appdata/app/real.bin; do dd if=$f of=/dev/null bs=1M iflag=direct status=none; done
read -r disk1_idle cache_idle <<<"$reads_idle"; read -r disk1_now cache_now <<<"$(sectors_read)"
((disk1_now > disk1_idle && cache_now > cache_idle)) || fail "the sector counters do not work, so this would test nothing"
echo 3 > /proc/sys/vm/drop_caches
reads_before=$(sectors_read)
for ((i = 0; i < 20; i++)); do
  for r in "/files?min=$((i * 10000000))" '/files?text=show' '/tree?path=media' /summary '/report?range=year' /docker /status; do
    jq -e '.error | not' >/dev/null <<<"$(ask "GET $r")" || fail "no answer to $r"
  done
done
sleep 65 # every one-minute measurement runs at least once
[[ $(sectors_read) == "$reads_before" ]] || fail "disks were read: sectors $reads_before, now $(sectors_read)"
echo "ok: 140 requests and a minute of measuring, 0 sectors read"

step "container traffic is measured and lands on the right disk"
docker exec good sh -c 'dd if=/dev/zero of=/config/t bs=1M count=200 conv=fsync 2>/dev/null; rm /config/t'
wait_for 100 "200 MB to cache by 'good'" 'GET /report?range=24h' '[.containers[] | select(.name == "good") | .pool.write] | add // 0 | . > 190000000 and . < 320000000'

step "added data"
fallocate -l 200M /mnt/disk1/added.bin; sync
wait_for 320 "added data is noticed" 'GET /summary' '.today.added > 180000000 and .today.added < 260000000'
rm /mnt/disk1/added.bin

step "a slow client blocks nobody"
(printf 'GET /sta'; sleep 8) | socat - "UNIX-CONNECT:$sock" & slow=$!
time check "answers meanwhile" '.now > 0' "$(ask 'GET /summary')"
kill $slow 2>/dev/null || true

step "bad input"
for bad in 'DELETE /containers' 'GET /files?min=%00%ff' 'GET' '' 'GET /tree?path=../../etc' "GET /$(head -c 20000 /dev/zero | tr '\0' a)"; do ask "$bad" >/dev/null || true; done
kill -0 $pid || fail "died on bad input"

step "clean stop, saved history, disks free to unmount"
grep -E 'VmRSS|Threads' /proc/$pid/status
kill -TERM $pid; time wait $pid || fail "bad exit code"
for p in "${brokers[@]}"; do ends_within 2 kill -0 "$p" || fail "broker survived"; done
rm -f "$sock"; start; sleep 1
check "history survived a restart" '.today.added > 180000000' "$(ask 'GET /summary')"
check "scans survived a restart, so nothing is read again" '.scans | length == 2' "$(ask 'GET /status')"
kill -KILL $pid; wait $pid 2>/dev/null || true; rm -f "$sock"; start; sleep 1
check "history survived a crash" '.today.added > 180000000' "$(ask 'GET /summary')"
ask 'POST /scan' >/dev/null; kill -TERM $pid; wait $pid || true

step "service script: races, traps and stopping"
rc=$(dirname "$0")/../package/usr/local/emhttp/plugins/usagelens/scripts/rc.usagelens
install -m 755 "$bin" /usr/local/sbin/usagelensd
mkdir -p /var/local/emhttp /boot/config/plugins && cp "$emhttp"/*.ini /var/local/emhttp/
mkdir "$work/elsewhere" && chmod 755 "$work/elsewhere" && echo keep > "$work/elsewhere/usagelens.pid"
ln -s "$work/elsewhere" /var/run/usagelens
! "$rc" start || fail "followed a planted link"
[[ $(stat -c %a "$work/elsewhere") == 755 && $(cat "$work/elsewhere/usagelens.pid") == keep ]] || fail "changed the link target"
rm /var/run/usagelens
for trap in link hardlink folder text numbers blank; do
  mkdir -m 700 /var/run/usagelens; echo precious > "$work/precious"
  case $trap in
    link) ln -s "$work/precious" /var/run/usagelens/usagelens.pid; ln -s "$work/precious" /var/run/usagelens/lock ;;
    hardlink) echo 123 > /var/run/precious; ln /var/run/precious /var/run/usagelens/usagelens.pid ;;
    folder) mkdir /var/run/usagelens/usagelens.pid ;;
    text) echo notes > /var/run/usagelens/usagelens.pid ;;
    numbers) printf '123\n456\n' > /var/run/usagelens/usagelens.pid ;;
    blank) printf '\n\n' > /var/run/usagelens/usagelens.pid ;;
  esac
  planted() { stat -c '%F %i %h %s %Y' /var/run/usagelens/usagelens.pid; [[ ! -f /var/run/usagelens/usagelens.pid ]] || od -c /var/run/usagelens/usagelens.pid; }
  planted=$(planted)
  ! "$rc" start || fail "started over a planted $trap"
  ! pgrep -x usagelensd || fail "left a process behind"
  [[ $(cat "$work/precious") == precious && $(cat /var/run/precious 2>/dev/null || echo 123) == 123 ]] || fail "changed the target of a $trap"
  [[ $(planted) == "$planted" ]] || fail "changed or removed a planted $trap"
  rm -r /var/run/usagelens
done
controllers=$(cat /sys/fs/cgroup/cgroup.subtree_control)
exec 7</mnt/disk1
for _ in 1 2 3 4; do "$rc" start & done; wait
[[ $(pgrep -xc usagelensd) == 3 ]] || fail "expected one daemon and two brokers"
exec 7<&-
# A scan may have the disk open for a moment; a descriptor we were handed would stay.
# Processes end while we look, so only the output counts, not the exit code of find.
held() { local found; found=$(find /proc/[0-9]*/fd -lname '/mnt/disk1' 2>/dev/null || true); [[ -n $found ]] && echo "$found"; }
ends_within 5 held || fail "a disk is kept busy by $(held)"
step "limits: whatever goes wrong in Usage Lens, the kernel holds it back"
group=$(echo /sys/fs/cgroup/usagelens.*); [[ -d $group ]] || fail "not exactly one group: $group"
own=/var/run/usagelens/usagelens.sock
mapfile -t ours < <(pgrep -x usagelensd | sort -n)
[[ $(sort -n "$group/cgroup.procs") == "$(printf '%s\n' "${ours[@]}")" ]] || fail "not exactly our three processes are limited: $(cat "$group/cgroup.procs")"
for p in "${ours[@]}"; do
  [[ $(cat "/proc/$p/oom_score_adj") == 1000 ]] || fail "others would go first when memory runs out"
  [[ $(ps -o ni= -p "$p") -ge 10 ]] || fail "$p has normal priority"
  grep -Eq '^Max core file size +0 ' "/proc/$p/limits" || fail "$p may leave a core file"
  grep -Eq '^Max address space +1073741824 ' "/proc/$p/limits" || fail "$p has no memory limit of its own"
done
[[ $(cat /sys/fs/cgroup/cgroup.subtree_control) == "$controllers" ]] || fail "changed the server's own groups"
[[ $(printf 'GET /status\n' | timeout 20 socat -t20 - "UNIX-CONNECT:$own" | jq .limited) == true ]] || fail "does not know that it is limited"
grep -H . "$group"/{cpu.max,cpu.weight,memory.max,memory.swap.max,memory.oom.group,pids.max,memory.current,pids.current}
used() { awk '/^usage_usec/{print $2}' "$group/cpu.stat"; }
before=$(used); bash -c "echo \$\$ > $group/cgroup.procs || exit 1; exec timeout 6 sh -c 'while :; do :; done'" || true
used=$((($(used) - before) / 1000)); echo "a runaway loop got $used ms of processor time in 6 s"
((used > 1500 && used < 3600)) || fail "the processor limit does not work"
# Something in our group takes all the memory it can get. The kernel ends the whole group.
others=$(docker ps -q | sort)
code=0; bash -c "echo \$\$ > $group/cgroup.procs || exit 1; exec tail /dev/zero" || code=$?
((code == 137)) || fail "the memory limit does not work: $code"
ends_within 5 pgrep -x usagelensd || fail "only a part of Usage Lens was ended"
[[ $(docker ps -q | sort) == "$others" ]] || fail "something else was ended too"
# What is left of the old group, or anything else of that name, is none of our business.
sleep 300 & other=$!
echo max > "$group/memory.max"; echo $other > "$group/cgroup.procs"; mkdir /sys/fs/cgroup/usagelens
for verb in start restart; do
  "$rc" $verb || fail "$verb fails because of other groups"
  [[ $(cat "$group/cgroup.procs") == "$other" && $(cat "$group/memory.max") == max && -d /sys/fs/cgroup/usagelens ]] || fail "touched a group of others"
  [[ $(printf 'GET /status\n' | timeout 20 socat -t20 - "UNIX-CONNECT:$own" | jq .limited) == true ]] || fail "not limited after $verb"
done
"$rc" stop; kill $other; wait $other || true
# The array starts before Docker's first container, and meanwhile somebody chooses No.
[[ -S /var/run/docker.sock ]] || fail "no Docker to wait for, so this would test nothing"
mkdir "$work/early"; mount --bind "$work/early" /sys/fs/cgroup
"$rc" start & start=$!
sleep 1; echo 'SERVICE="disable"' > /boot/config/plugins/usagelens/usagelens.cfg
"$rc" apply "" || fail "No got lost"
wait $start || fail "bad exit code"; umount /sys/fs/cgroup
! pgrep -x usagelensd || fail "started although somebody had chosen No"
rm /boot/config/plugins/usagelens/usagelens.cfg
rmdir "$group" /sys/fs/cgroup/usagelens
sleep 1; for g in /sys/fs/cgroup/usagelens.*; do [[ ! -d $g ]] || rmdir "$g"; done
# A kernel without these control groups: it starts all the same.
mkdir "$work/noctl"; mount --bind "$work/noctl" /sys/fs/cgroup
"$rc" start || fail "does not start without control groups"
umount /sys/fs/cgroup
[[ $(pgrep -xc usagelensd) == 3 ]] || fail "expected one daemon and two brokers"
! grep -q usagelens "/proc/$(cat /var/run/usagelens/usagelens.pid)/cgroup" || fail "it was limited after all, so this tested nothing"
[[ $(printf 'GET /status\n' | timeout 20 socat -t20 - "UNIX-CONNECT:$own" | jq .limited) == false ]] || fail "claims limits it does not have"

step "service script: stopping during a restart, a late start and a stuck lock"
"$rc" status; "$rc" restart
[[ $(pgrep -xc usagelensd) == 3 ]] || fail "restart left something behind"
# The array stops while a restart hangs on a daemon that does not react.
kill -STOP "$(cat /var/run/usagelens/usagelens.pid)"
old=$(cat /var/run/usagelens/usagelens.pid)
"$rc" restart > "$work/restart" & restart=$!
sleep 0.5
began=$SECONDS
"$rc" stop || fail "stop gave up during a restart"
((SECONDS - began <= 20)) || fail "stop took $((SECONDS - began)) s during a restart"
wait $restart || fail "the restart did not work, so this tested nothing"
grep -q started "$work/restart" || fail "the restart started nothing"
[[ ! -d /proc/$old ]] || fail "the old daemon is still there"
ends_within 2 pgrep -x usagelensd || fail "a stop during a restart left a daemon behind"
[[ ! -e /var/run/usagelens/usagelens.pid && ! -e /var/run/usagelens/usagelens.sock ]] || fail "leftovers after stop"
# A machine so busy that the daemon appears late: start must not leave it to surprise a later stop.
mkdir "$work/slow"
printf '#!/bin/sh\nsleep 4\nexec %s "$@"\n' "$(command -v setsid)" > "$work/slow/setsid"; chmod 755 "$work/slow/setsid"
! PATH="$work/slow:$PATH" "$rc" start || fail "claimed a start that had not happened"
"$rc" stop; sleep 4
! pgrep -x usagelensd || fail "a daemon appeared after stop"
# Somebody holds the lock for ever: stop still ends the daemon, but does not claim success.
"$rc" start
flock /var/run/usagelens sleep 30 & holder=$!
sleep 0.5; began=$SECONDS
! "$rc" stop || fail "claimed success without the lock"
((SECONDS - began <= 20)) || fail "stop without the lock took $((SECONDS - began)) s"
[[ -e /var/run/usagelens/usagelens.pid ]] || fail "removed files without the lock"
ends_within 2 pgrep -x usagelensd || fail "still running after a stop without the lock"
pkill -P $holder || true; wait $holder || true
"$rc" start
began=$SECONDS; "$rc" stop
((SECONDS - began <= 12)) || fail "stop took $((SECONDS - began)) s"
ends_within 2 pgrep -x usagelensd || fail "still running after stop"

step "switched off: nothing but a settings page that showed it starts Usage Lens again"
off=/boot/config/plugins/usagelens/off-switch.txt cfg=/boot/config/plugins/usagelens/usagelens.cfg
[[ $(cat $off) == "Usage Lens off switch: 0" ]] || fail "unexpected switch: $(cat $off)"
echo "Usage Lens off switch: 1" > $off
for verb in start restart apply "apply 123"; do
  # shellcheck disable=SC2086 # two words
  "$rc" $verb | tee "$work/verb"; grep -q "switched itself off" "$work/verb" || fail "$verb does not say why nothing starts"
  ! pgrep -x usagelensd || fail "$verb started it again"
done
# Something else is changed while the page says No; then a page from before the shutdown says Yes.
echo 'SERVICE="disable"' > $cfg; "$rc" apply "$(stat -c %Y $off)"
echo 'SERVICE="enable"' > $cfg; "$rc" apply ""
! pgrep -x usagelensd || fail "an old page started it again"
"$rc" apply "$(stat -c %Y $off)"
[[ $(pgrep -xc usagelensd) == 3 && $(cat $off) == "Usage Lens off switch: 0" ]] || fail "could not be switched on again"
"$rc" stop

step "killed while it scans, it stays off; killed at rest or stopped while it scans, it starts again"
# Many folders, and rests between them, so that there is time to end it half-way.
mkdir -p /mnt/disk1/many; (cd /mnt/disk1/many; seq 1 60000 | xargs mkdir)
printf 'SERVICE="enable"\nSCAN="manual"\nSCAN_SPEED="gentle"\n' > $cfg
daemon() { cat /var/run/usagelens/usagelens.pid; }
local_ask() { printf '%s\n' "$1" | timeout 20 socat -t20 - UNIX-CONNECT:/var/run/usagelens/usagelens.sock; }
scanning() {
  sleep 2; local_ask 'POST /scan' >/dev/null
  for ((i = 0; i < 200; i++)); do
    [[ $(local_ask 'GET /status' | jq -r '.scan.disk // ""') == disk1 && $(cat $off) == *4 ]] && return
    sleep 0.1
  done
  fail "no scan to interrupt, so this would test nothing: $(cat $off)"
}
"$rc" start; scanning
"$rc" stop; [[ $(cat $off) == *0 ]] || fail "a normal stop during a scan looks like a crash"
"$rc" start; sleep 2; kill -KILL "$(daemon)"
ends_within 5 pgrep -x usagelensd; [[ $(cat $off) == *0 ]] || fail "at rest, but noted work"
"$rc" start; scanning; kill -KILL "$(daemon)"; ends_within 5 pgrep -x usagelensd
"$rc" start | tee "$work/verb"; grep -q "while it was measuring" "$work/verb" || fail "does not say why nothing starts"
! pgrep -x usagelensd || fail "started again after a crash during a scan"
"$rc" apply "$(stat -c %Y $off)"
[[ $(pgrep -xc usagelensd) == 3 && $(cat $off) == *0 ]] || fail "could not be switched on again"
"$rc" stop; rm -r /mnt/disk1/many

for foreign in 'Usage Lens off switch: 1 or not\n' 'Usage Lens off switch: 1\0' 'Usage Lens off switch: 5\n' 'hello\n'; do
  # shellcheck disable=SC2059 # it is a format
  printf "$foreign" > $off; before=$(sha256sum $off)
  ! "$rc" apply "$(stat -c %Y $off)" || fail "started with a file that is not ours"
  [[ $(sha256sum $off) == "$before" ]] || fail "touched a file that is not ours"
done
rm $off $cfg
echo hello > /boot/config/plugins/usagelens/history-a.bin
! "$rc" start || fail "started on top of a file that is not ours"
[[ $(cat /boot/config/plugins/usagelens/history-a.bin) == hello ]] || fail "touched a file that is not ours"
docker rm -f good lost ram >/dev/null
rm -rf /mnt/cache/appdata/app/* # what the 'good' container wrote during the test
umount /mnt/disk1 /mnt/cache || fail "a disk was still in use"
echo; echo "ALL PASSED"
