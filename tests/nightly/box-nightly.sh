#!/usr/bin/env bash
# box-nightly.sh -- the CSI driver's SPDK-side tests, which CI cannot run,
# against the newest main, on one Linux host, once a night.
#
# GitHub's hosted runners have no spare disk, no nvme_tcp and no hugepages,
# so CI (system-chainsaw) runs the nfs-only suite alone. The legs below ran
# only by hand, mostly at release time; a regression no unit test could see
# sat from 2026-08-02 to 2026-10-22 that way (tests/chaos/README.md, "Why it
# is a gate").
#
# Legs, one after another, each on its own throwaway kind cluster, all on
# images built once here as published (cargo zigbuild, musl; BUILD=0):
#   spdk    tests/system/kind-spdk.sh SYS_RW=1: the standard,
#           clean-shutdown and replica-rebuild Chainsaw suites, over a loop
#           device on a sparse file (no disk is wiped)
#   barrier kind-spdk.sh SUITES=barrier: the raid1 membership barrier drill,
#           on a cluster of its own with /sys read-only, as it was checked
#   drop    kind-spdk.sh SUITES=replica-drop: a 3-replica volume's leg cut
#           (8 s, 90 s) and its spdk-tgt killed under a QD1 writer; each
#           replica read on its own (tests/system/kind-replica-drop-drill.sh),
#           with /sys read-only, as it was checked; its artifacts in drop/art
#   sanity  tests/sanity/kind-sanity.sh: csi-sanity, four passes. It runs
#           every spec whatever fails, so this leg fails on a failed spec
#           that sanity-known-failures.txt does not list, and on a listed
#           one that passed (the list is stale: shorten it)
#   pnfs    tests/system/kind-nfs-only.sh PNFS=1: the pNFS suite
#
# Results: $WORK/results/<UTC stamp>-<sha>/ (SUMMARY, build.log, a log and
# the reports of each leg), $WORK/results/latest, and a line per run in
# $WORK/history.tsv. Exit 0: every leg passed, or main has not moved since
# the last run. 1: a leg failed. 2: nothing ran (the preflight refused, or
# the build failed); history.tsv or SUMMARY says why.
#
# The preflight refuses to share the host: another kind cluster is up (a
# leg's cleanup deletes every flint NVMe-oF controller in the one host
# kernel, which would cut that rig's volumes), a volume group flintkindspdk
# is not ours, or free disk is short.
#
# Env: WORK (/mnt/nvme/nightly)  SRC ($HOME/nightly/src, a clone that is
#      this runner's alone: it is reset to origin/$REF every run)  CTX
#      ($HOME/nightly/ctx; SRC and CTX stay under $HOME, where a
#      snap-packaged docker can read a build context)  REF (main)
#      LEGS ("spdk barrier drop sanity pnfs")  FORCE (0; 1 = run even if the last run
#      tested this commit)  SPDK_DISK_SERIAL (unset: the SPDK legs run on a
#      loop device over a sparse file of SPDK_DISK_SIZE, 60G, in $WORK; set:
#      on the whole disk with that serial, found by serial because device
#      names can change across reboots, and WIPED by every SPDK leg)
#      MIN_ROOT_GB (15)
#      MIN_WORK_GB (60)  KEEP_RESULTS (30)  MAX_TARGET_GB (60)
#      NVME_IO_TIMEOUT (600: the host's nvme_core io_timeout during the SPDK
#      legs; restored after. On kind a kernel NVMe/TCP controller that resets
#      never reconnects (tests/sanity/README.md), so a fault that stalls I/O
#      past the 30 s default loses the path for good, which a real node
#      does not)
#      $HOME/nightly/env is sourced first, if it exists (PATH and the like).
set -uo pipefail   # not -e: a leg's failure is recorded, not fatal

[ -f "$HOME/nightly/env" ] && . "$HOME/nightly/env"
WORK="${WORK:-/mnt/nvme/nightly}"
SRC="${SRC:-$HOME/nightly/src}"
CTX="${CTX:-$HOME/nightly/ctx}"
REF="${REF:-main}"
LEGS="${LEGS:-spdk barrier drop sanity pnfs}"
FORCE="${FORCE:-0}"
SPDK_DISK_SIZE="${SPDK_DISK_SIZE:-60G}"
MIN_ROOT_GB="${MIN_ROOT_GB:-15}"
MIN_WORK_GB="${MIN_WORK_GB:-60}"
KEEP_RESULTS="${KEEP_RESULTS:-30}"
MAX_TARGET_GB="${MAX_TARGET_GB:-60}"
NVME_IO_TIMEOUT="${NVME_IO_TIMEOUT:-600}"
IO_TIMEOUT=/sys/module/nvme_core/parameters/io_timeout
REG_PORT=5002
VG=flintkindspdk
HERE="$(cd "$(dirname "$0")" && pwd)"
export TMPDIR="$HOME/tmp"   # a snap docker cannot see /tmp
export PATH="$WORK/go/bin:$PATH"
mkdir -p "$WORK/results" "$TMPDIR"
STAMP=$(date -u +%Y%m%dT%H%MZ)

say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }
hist() { printf '%s\t%s\t%s\t%s\n' "$STAMP" "$1" "$2" "$3" >> "$WORK/history.tsv"; }
refuse() { say "REFUSED: $1"; hist "${SHA:--}" REFUSED "$1"; exit 2; }
gb_free() { df --output=avail -BG "$1" | tail -1 | tr -dc 0-9; }
mmss() { printf '%dm%02ds' $(( $1 / 60 )) $(( $1 % 60 )); }

exec 9>"$WORK/lock"
flock -n 9 || { say "another run holds $WORK/lock"; exit 2; }

for t in git docker kind kubectl helm chainsaw cargo-zigbuild go python3 losetup flock; do
  command -v "$t" >/dev/null || refuse "$t not found in PATH"
done
sudo -n true 2>/dev/null || refuse "passwordless sudo is needed (losetup, LVM, NVMe controllers)"

# ── the commit ──
[ -d "$SRC/.git" ] || refuse "$SRC is not a clone (see tests/nightly/README.md)"
git -C "$SRC" fetch -q --depth 1 origin "$REF" || refuse "git fetch origin $REF failed"
git -C "$SRC" reset -q --hard FETCH_HEAD && git -C "$SRC" clean -qfdx || refuse "could not reset $SRC"
SHA=$(git -C "$SRC" rev-parse --short=8 HEAD)
SUBJECT=$(git -C "$SRC" log -1 --format=%s)
last=$(awk -F'\t' '$3 != "REFUSED" { s = $2 } END { print s }' "$WORK/history.tsv" 2>/dev/null)
if [ "$FORCE" != 1 ] && [ "$last" = "$SHA" ]; then
  say "$REF is still $SHA, which the last run tested; FORCE=1 runs it again"
  exit 0
fi
# The helpers travel with the commit under test; a main without them yet
# (this runner installed from a branch) uses the copies beside the runner.
NIGHTLY="$SRC/tests/nightly"
[ -f "$NIGHTLY/junit-failures.py" ] || NIGHTLY="$HERE"

# ── preflight: this host is ours for the night, or nothing runs ──
for c in $(kind get clusters 2>/dev/null); do
  case "$c" in
    nightly-*) say "deleting $c, a killed run's"
               kind delete cluster --name "$c" >/dev/null 2>&1
               docker rm -f -v "$c-registry" >/dev/null 2>&1 ;;
    *) refuse "kind cluster $c is up: another rig shares this host" ;;
  esac
done
# A registry whose cluster was deleted still holds REG_PORT, and every leg's
# own registry then fails to start (2026-12-09: a hand-run rig's, left up).
for c in $(docker ps --filter "publish=$REG_PORT" --format '{{.Names}}' 2>/dev/null); do
  case "$c" in
    nightly-*-registry) say "removing $c, a killed run's registry"
                        docker rm -f -v "$c" >/dev/null 2>&1 ;;
    *) refuse "container $c holds 127.0.0.1:$REG_PORT: another rig's registry" ;;
  esac
done
IMG="$WORK/kind-spdk.img"
for l in $(losetup -nO NAME -j "$IMG" 2>/dev/null); do
  say "detaching $l, a killed run's loop device"
  sudo -n vgremove -f "$VG" >/dev/null 2>&1
  sudo -n pvremove -f "$l" >/dev/null 2>&1
  sudo -n losetup -d "$l"
done
restore_io_timeout() {
  [ -f "$WORK/io_timeout.saved" ] || return 0
  sudo -n tee "$IO_TIMEOUT" < "$WORK/io_timeout.saved" >/dev/null && rm -f "$WORK/io_timeout.saved"
}
restore_io_timeout   # a killed run's
SPDK_DISK=""
if [ -n "${SPDK_DISK_SERIAL:-}" ]; then
  SPDK_DISK=$(lsblk -dnpo NAME,SERIAL | awk -v s="$SPDK_DISK_SERIAL" '$2 == s { print $1 }')
  [ -n "$SPDK_DISK" ] || refuse "no disk has the serial $SPDK_DISK_SERIAL (SPDK_DISK_SERIAL)"
fi
# The rig's volume group on our own disk is a killed run's (kind-spdk.sh
# removes it); on any other device it is another rig's.
pv=$(sudo -n pvs --noheadings -o pv_name -S "vg_name=$VG" 2>/dev/null | tr -d ' ')
[ -z "$pv" ] || [ "$pv" = "$SPDK_DISK" ] || refuse "volume group $VG is on $pv, not on this runner's disk"
[ "$(gb_free /)" -ge "$MIN_ROOT_GB" ] || refuse "/ has $(gb_free /) GB free, under $MIN_ROOT_GB (kind and docker live there)"
[ "$(gb_free "$WORK")" -ge "$MIN_WORK_GB" ] || refuse "$WORK has $(gb_free "$WORK") GB free, under $MIN_WORK_GB"

OUT="$WORK/results/$STAMP-$SHA"
mkdir -p "$OUT"
ln -sfn "$OUT" "$WORK/results/latest"
TAG="nightly-$SHA"
declare -A RESULT DUR
say "run $STAMP: $REF $SHA ($SUBJECT), legs: $LEGS, results $OUT"

# ── build once, as published ──
image() { # <image> <Dockerfile> <binary>...: Dockerfile.*.prebuilt over the musl binaries
  local name=$1 dockerfile=$2 b; shift 2
  rm -rf "$CTX" && mkdir -p "$CTX/amd64" || return 1
  for b in "$@"; do cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/$b" "$CTX/amd64/" || return 1; done
  DOCKER_BUILDKIT=1 docker build -q --platform linux/amd64 --build-arg BIN_DIR=. \
    -f "$SRC/spdk-csi-driver/docker/$dockerfile" -t "localhost:$REG_PORT/dilipdalton/$name:$TAG" "$CTX"
}
build() {
  local spdk_tag
  export CARGO_TARGET_DIR="$WORK/target" CARGO_INCREMENTAL=0
  if [ -d "$CARGO_TARGET_DIR" ] && [ "$(du -s -BG "$CARGO_TARGET_DIR" | tr -dc 0-9)" -gt "$MAX_TARGET_GB" ]; then
    say "the cargo target is over $MAX_TARGET_GB GB: starting it cold"
    rm -rf "$CARGO_TARGET_DIR"
  fi
  (cd "$SRC/spdk-csi-driver" && nice -n 10 cargo zigbuild --locked --release \
    --target x86_64-unknown-linux-musl \
    --bin csi-driver --bin flint-nfs-server --bin flint-pnfs-mds --bin flint-pnfs-ds) || return 1
  image flint-driver Dockerfile.csi.prebuilt csi-driver flint-nfs-server || return 1
  image flint-pnfs Dockerfile.pnfs.prebuilt flint-pnfs-mds flint-pnfs-ds || return 1
  rm -rf "$CTX"
  spdk_tag=$(awk '/^  spdkTarget:/{f=1} f&&/tag:/{gsub(/"/,"",$2); print $2; exit}' "$SRC/flint-csi-driver-chart/values.yaml")
  DOCKER_BUILDKIT=1 docker build -q --build-arg BASE_IMAGE="dilipdalton/spdk-tgt:$spdk_tag" \
    -f "$SRC/spdk-csi-driver/docker/Dockerfile.spdk_kind" \
    -t "localhost:$REG_PORT/dilipdalton/spdk-tgt-kind:$TAG" "$SRC/spdk-csi-driver/docker"
}

# ── the legs ──
kind_spdk() { # <leg> <suites> [VAR=value...]: kind-spdk.sh on SPDK_DISK, or a fresh loop device
  local leg=$1 suites=$2 disk=$SPDK_DISK confirm=${SPDK_DISK_SERIAL:-} loop="" rc; shift 2
  if [ -z "$disk" ]; then
    rm -f "$IMG" && truncate -s "$SPDK_DISK_SIZE" "$IMG" || return 1
    loop=$(sudo -n losetup --find --show --direct-io=on "$IMG") || return 1
    disk=$loop confirm=$IMG
  fi
  cat "$IO_TIMEOUT" > "$WORK/io_timeout.saved" &&
    echo "$NVME_IO_TIMEOUT" | sudo -n tee "$IO_TIMEOUT" >/dev/null || return 1
  mkdir -p "$OUT/$leg"
  env "$@" CLUSTER="nightly-$leg" REG_PORT=$REG_PORT TAG=$TAG BUILD=0 DISK="$disk" CONFIRM_WIPE="$confirm" \
    KUBECONFIG_PRIVATE="$OUT/$leg/kubeconfig" SUITES="$suites" REPORT_DIR="$OUT/$leg" \
    "$SRC/tests/system/kind-spdk.sh"
  rc=$?
  restore_io_timeout
  if [ -n "$loop" ]; then sudo -n losetup -d "$loop"; rm -f "$IMG"; fi
  return "$rc"
}
leg_spdk() { kind_spdk spdk "standard clean-shutdown replica-rebuild" SYS_RW=1; }
leg_barrier() { kind_spdk barrier barrier; }
leg_drop() { kind_spdk drop replica-drop ART="$OUT/drop/art"; }
leg_sanity() {
  local w="$WORK/sanity" pass d="$OUT/sanity"
  CLUSTER=nightly-sanity REG_PORT=$REG_PORT TAG=$TAG BUILD=0 NICE_SPDK=1 WORK="$w" \
    PASSES="raw-r1 raw-r3 shim-r1 shim-r3" "$SRC/tests/sanity/kind-sanity.sh" || return 1
  rm -rf "$d" && cp -r "$w/results" "$d" || return 1
  for pass in raw-r1 raw-r3 shim-r1 shim-r3; do
    python3 "$NIGHTLY/junit-failures.py" "$d/$pass/junit.xml" | awk -F'\t' -v p="$pass" '{ print p "\t" $2 }'
  done | LC_ALL=C sort -u > "$d/failed.txt"
  grep -v '^#' "$NIGHTLY/sanity-known-failures.txt" 2>/dev/null | grep . | LC_ALL=C sort -u > "$d/known.txt"
  LC_ALL=C comm -23 "$d/failed.txt" "$d/known.txt" > "$d/new-failures.txt"
  LC_ALL=C comm -13 "$d/failed.txt" "$d/known.txt" > "$d/known-but-passed.txt"
  [ ! -s "$d/new-failures.txt" ] && [ ! -s "$d/known-but-passed.txt" ]
}
leg_pnfs() {
  mkdir -p "$OUT/pnfs"
  CLUSTER=nightly-pnfs REG_PORT=$REG_PORT TAG=$TAG BUILD=0 PNFS=1 REPORT_DIR="$OUT/pnfs" \
    KUBECONFIG_PRIVATE="$OUT/pnfs/kubeconfig" "$SRC/tests/system/kind-nfs-only.sh"
}

run() { # <name> <function>: its log, its result, how long it took
  local t0=$SECONDS rc
  say "$1: start"
  "$2" > "$OUT/$1.log" 2>&1
  rc=$?
  DUR[$1]=$(( SECONDS - t0 ))
  if [ "$rc" = 0 ]; then RESULT[$1]=PASS; else RESULT[$1]=FAIL; fi
  say "$1: ${RESULT[$1]} in $(mmss "${DUR[$1]}")"
  return "$rc"
}

VERDICT=PASS
if run build build; then
  for leg in $LEGS; do
    case "$leg" in
      spdk|barrier|drop|sanity|pnfs) run "$leg" "leg_$leg" || VERDICT=FAIL ;;
      *) RESULT[$leg]=FAIL; DUR[$leg]=0; VERDICT=FAIL; say "unknown leg $leg" ;;
    esac
  done
else
  VERDICT=NO-RUN
fi

# ── report ──
{
  echo "flint nightly $STAMP: $REF $SHA \"$SUBJECT\""
  printf '%-7s %-5s %s\n' build "${RESULT[build]}" "$(mmss "${DUR[build]}")"
  [ "${RESULT[build]}" = PASS ] || tail -15 "$OUT/build.log" | sed 's/^/            /'
  for leg in $LEGS; do
    [ -n "${RESULT[$leg]:-}" ] || continue
    printf '%-7s %-5s %s\n' "$leg" "${RESULT[$leg]}" "$(mmss "${DUR[$leg]}")"
    [ "${RESULT[$leg]}" = PASS ] && continue
    case "$leg" in
      sanity)
        sed 's/^/          new failure: /' "$OUT/sanity/new-failures.txt" 2>/dev/null
        sed 's/^/          listed as known, passed: /' "$OUT/sanity/known-but-passed.txt" 2>/dev/null ;;
      *)
        ls "$OUT/$leg"/*.xml >/dev/null 2>&1 &&
          python3 "$NIGHTLY/junit-failures.py" "$OUT/$leg"/*.xml | sed 's/^/          failed: /'
        grep -E '^ *✗' "$OUT/$leg.log" | head -10 | sed 's/^ */          /' ;;
    esac
    echo "          last lines of $leg.log:"
    # (not spdk_tgt's once-a-second reactor stats, which a failed leg's log ends in)
    grep -v -E 'reactor\.c:.*get_rusage' "$OUT/$leg.log" | tail -5 | sed 's/^/            /'
  done
  echo "verdict $VERDICT"
  [ ! -f "$SRC/tests/nightly/box-nightly.sh" ] || cmp -s "$0" "$SRC/tests/nightly/box-nightly.sh" ||
    echo "note: $REF's tests/nightly/box-nightly.sh is not the runner that ran ($0): reinstall it (tests/nightly/README.md)"
} > "$OUT/SUMMARY"
legs_tsv=$(for leg in build $LEGS; do [ -n "${RESULT[$leg]:-}" ] && printf '%s=%s ' "$leg" "${RESULT[$leg]}"; done)
hist "$SHA" "$VERDICT" "$legs_tsv"
cat "$OUT/SUMMARY" >&2

# ── keep the host tidy for the next night ──
ls -1d "$WORK"/results/2*/ 2>/dev/null | head -n "-$KEEP_RESULTS" | xargs -r rm -rf
docker images --format '{{.Repository}}:{{.Tag}}' |
  grep -E "^localhost:$REG_PORT/dilipdalton/(flint-driver|flint-pnfs|spdk-tgt-kind):nightly-" |
  grep -v ":$TAG\$" | xargs -r docker rmi -f >/dev/null 2>&1

case "$VERDICT" in PASS) exit 0 ;; FAIL) exit 1 ;; *) exit 2 ;; esac
