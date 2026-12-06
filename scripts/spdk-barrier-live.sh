#!/usr/bin/env bash
# spdk-barrier-live.sh IMAGE: series 0014 (raid1 membership barrier) on a built spdk-tgt image,
# with real I/O through the bdev layer.
#
#   docker build -f spdk-csi-driver/docker/Dockerfile.spdk -t spdk-tgt:test spdk-csi-driver
#   WORK=/var/tmp/barrier-live CORE=3 scripts/spdk-barrier-live.sh spdk-tgt:test
#
# spdk_dd (in the image) copies 64 KiB into a raid1 over three aio bdevs, files in WORK, so
# the data outlives the app. The third base sits behind an error bdev that fails its first
# write. Three runs:
#   stock    no barrier: the copy completes at once though a base failed (raid1 as shipped)
#   confirm  barrier, no timeout: the writes are held and get_bdevs reports the loss; after
#            bdev_raid_confirm_membership the copy completes, and both good bases have the data
#   expire   barrier, barrier_hold_ms 3000: each write is held 3 s, then fails
#   fail     barrier, no timeout: the writes are held until bdev_raid_fail_membership, which
#            fails them and every later one that misses a base, so the copy ends at once
#
# In the confirm run a confirm naming another uuid (a raid created again since the read) is
# refused and the writes stay held; the real one names the raid's uuid.
#
# Needs docker and python3 on the host. WORK must be on a filesystem that takes O_DIRECT
# (bdev_aio opens with it), so not a tmpfs. The container runs unprivileged with no hugepages
# (--no-huge) and no PCI, its reactor on host core CORE. spdk_dd runs with --aio: Docker's
# default seccomp profile refuses io_uring, which spdk_dd uses for its file side otherwise.
# Exits with the number of failed checks (0: LIVE BARRIER PASS).
set -u
IMG=${1:?usage: spdk-barrier-live.sh IMAGE}
D=${WORK:-$PWD/spdk-barrier-live}
CORE=${CORE:-0}
C=spdk-barrier-live
rm -rf "$D"; mkdir -p "$D"; D=$(cd "$D" && pwd)
docker rm -f "$C" >/dev/null 2>&1
docker run -d --rm --name "$C" -m 4g --cpus 2 -v "$D:/data" \
    --entrypoint sleep "$IMG" infinity >/dev/null || exit 1
trap 'docker rm -f "$C" >/dev/null 2>&1' EXIT
x() { docker exec "$C" "$@"; }
rpc() { x python3 /usr/local/scripts/rpc.py -s /var/tmp/dd.sock "$@"; }
fails=0
ok() { echo "PASS $*"; }
bad() { echo "FAIL $*"; fails=$((fails + 1)); }

x sh -c 'head -c 65536 /dev/urandom > /data/in'
conf() {  # conf BARRIER HOLD_MS
    local extra=""
    [ "$1" = true ] && extra=", \"membership_barrier\": true, \"barrier_hold_ms\": $2"
    x sh -c "for i in 0 1 2; do rm -f /data/b\$i; truncate -s 8M /data/b\$i; done"
    cat > "$D/dd.json" <<EOF
{"subsystems": [{"subsystem": "bdev", "config": [
  {"method": "bdev_aio_create", "params": {"name": "a0", "filename": "/data/b0", "block_size": 512}},
  {"method": "bdev_aio_create", "params": {"name": "a1", "filename": "/data/b1", "block_size": 512}},
  {"method": "bdev_aio_create", "params": {"name": "a2", "filename": "/data/b2", "block_size": 512}},
  {"method": "bdev_error_create", "params": {"base_name": "a2"}},
  {"method": "bdev_raid_create", "params": {"name": "r1", "raid_level": "raid1",
      "base_bdevs": ["a0", "a1", "EE_a2"]$extra}},
  {"method": "bdev_error_inject_error", "params": {"name": "EE_a2", "io_type": "write",
      "error_type": "failure", "num": 1}}
]}]}
EOF
}
dd_start() {  # the copy, in the background; its status lands in /data/dd.rc
    x rm -f /data/dd.rc /data/dd.log
    docker exec -d "$C" sh -c "timeout 60 spdk_dd --no-huge -s 512 -u -m [$CORE] -r /var/tmp/dd.sock --aio \
        --json /data/dd.json --if=/data/in --ob=r1 --bs=4096 --count=16 > /data/dd.log 2>&1; echo \$? > /data/dd.rc"
}
dd_wait() {  # dd_wait SECONDS: the copy's exit status, or "running"
    local i
    for i in $(seq 1 "$1"); do [ -s "$D/dd.rc" ] && { cat "$D/dd.rc"; return; }; sleep 1; done
    echo running
}
same() { cmp -s -n 65536 "$D/in" "$D/$1"; }

echo "== stock (no barrier)"
conf false 0; dd_start
rc=$(dd_wait 20)
[ "$rc" = 0 ] && ok "stock: the copy completes (rc 0) with a base failed" || { bad "stock: rc $rc"; cat "$D/dd.log"; }
same b0 && same b1 && ok "stock: a0 and a1 have the data" || bad "stock: a0/a1 data"

echo "== confirm (barrier, no timeout)"
conf true 0; dd_start
sleep 5
rc=$(dd_wait 1)
[ "$rc" = running ] && ok "confirm: the copy is held (still running after 5 s)" || { bad "confirm: ended rc $rc before the confirm"; cat "$D/dd.log"; }
info=$(rpc bdev_raid_get_bdevs all 2>&1)
echo "$info" | python3 -c 'import json,sys; b=json.load(sys.stdin)[0]; print(json.dumps({k: b[k] for k in ("name","state","num_base_bdevs_operational","membership_barrier")}))' 2>&1 | sed 's/^/   /'
echo "$info" | python3 -c '
import json, sys
m = json.load(sys.stdin)[0]["membership_barrier"]
lost = m["lost"]
assert m["seq"] == 1 and m["confirmed_seq"] == 0 and m["held"] >= 1, m
assert m["settled"] is True and m["failed"] is False, m
assert len(lost) == 1 and lost[0]["name"] == "EE_a2" and lost[0]["seq"] == 1 and not lost[0]["confirmed"], lost
' && ok "confirm: get_bdevs reports loss seq 1 (EE_a2) unconfirmed, writes held, settled" || bad "confirm: get_bdevs did not report the held loss"
uuid=$(echo "$info" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["uuid"])')
out=$(rpc bdev_raid_confirm_membership r1 1 -u 00000000-0000-4000-8000-000000000001 2>&1)
echo "$out" | grep -q "created again" && ok "confirm: a confirm naming another uuid is refused (ESTALE)" ||
    { bad "confirm: a wrong-uuid confirm was not refused"; echo "$out" | sed 's/^/   /'; }
sleep 1
rc=$(dd_wait 1)
[ "$rc" = running ] && ok "confirm: the writes stay held after the refused confirm" || bad "confirm: rc $rc after the refused confirm"
out=$(rpc bdev_raid_confirm_membership r1 1 -u "$uuid" 2>&1)
echo "   confirm_membership -u $uuid: $out"
rc=$(dd_wait 20)
[ "$rc" = 0 ] && ok "confirm: after the confirm the copy completes (rc 0)" || { bad "confirm: rc $rc after the confirm"; cat "$D/dd.log"; }
same b0 && same b1 && ok "confirm: a0 and a1 have the data" || bad "confirm: a0/a1 data"
same b2 && bad "confirm: the failed base has the data" || ok "confirm: the failed base does not"

echo "== expire (barrier, barrier_hold_ms 3000)"
conf true 3000; t0=$(date +%s); dd_start
sleep 1
held=$(rpc bdev_raid_get_bdevs all 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["membership_barrier"]["held"])' 2>&1)
[ "$held" -ge 1 ] 2>/dev/null && ok "expire: $held write(s) held at 1 s" || bad "expire: held = $held at 1 s"
# spdk_dd never looks at a bdev write's status (_dd_write_bdev_done ignores `success`), so its
# exit code can't show a failed write: the barrier's own counters are the oracle here.
sleep 4
m=$(rpc bdev_raid_get_bdevs all 2>/dev/null | python3 -c 'import json,sys; m=json.load(sys.stdin)[0]["membership_barrier"]; print(m["expired"], m["held"], m["confirmed_seq"])' 2>&1)
set -- $m
[ "${1:-0}" -ge 1 ] 2>/dev/null && [ "${2:-0}" -ge 1 ] && [ "${3:-}" = 0 ] &&
    ok "expire: at 5 s, $1 write(s) failed at barrier_hold_ms, $2 more held, loss still unconfirmed" ||
    bad "expire: expired/held/confirmed_seq = $m at 5 s"
rc=$(dd_wait 40); t=$(( $(date +%s) - t0 ))
# 16 writes, two in flight, each held 3 s while the loss stays unconfirmed: about 24 s
[ "$rc" = 0 ] && [ "$t" -ge 20 ] && ok "expire: every write was held to the timeout (the copy took ${t} s; spdk_dd ignores write status)" ||
    { bad "expire: rc $rc after ${t} s"; cat "$D/dd.log"; }

echo "== fail (barrier, no timeout, bdev_raid_fail_membership)"
conf true 0; dd_start
sleep 3
rc=$(dd_wait 1)
[ "$rc" = running ] && ok "fail: the copy is held (still running after 3 s)" || { bad "fail: ended rc $rc before the fail"; cat "$D/dd.log"; }
t0=$(date +%s)
out=$(rpc bdev_raid_fail_membership r1 2>&1)
echo "   fail_membership: $out"
# No confirm is ever sent: a copy that ends had its held writes, and every later one that
# missed a base, completed as failed (spdk_dd does not look at the status).
rc=$(dd_wait 15); t=$(( $(date +%s) - t0 ))
[ "$rc" = 0 ] && [ "$t" -le 5 ] && ok "fail: the copy ends ${t} s after the fail, with no confirm" ||
    { bad "fail: rc $rc after ${t} s"; cat "$D/dd.log"; }
same b2 && bad "fail: the failed base has the data" || ok "fail: the failed base does not"

echo "== $([ $fails = 0 ] && echo "LIVE BARRIER PASS" || echo "LIVE BARRIER FAIL: $fails")"
exit $fails
