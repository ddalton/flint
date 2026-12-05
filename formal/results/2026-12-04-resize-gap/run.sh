#!/usr/bin/env bash
# run.sh: rev 18's gap check on one machine. Each named cfg (default: all of cfg/) through
# tla-mc, compiled, in a fresh work/NAME/ with the wrapper and rev 18 copied in and md5-asserted.
# One RUN and one DONE line a cfg in runs.out; logs in logs/ (gitignored).
#   TLAMC=... WORKERS=40 ./run.sh [cfg/Gap_lost_r2f1a3.cfg ...]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
formal=$(cd "$here/../.." && pwd)
cd "$here"
md5of() { if command -v md5sum >/dev/null 2>&1; then md5sum < "$1" | cut -c1-8; else md5 -q "$1" | cut -c1-8; fi; }
TLAMC=${TLAMC:-tla-mc}
WORKERS=${WORKERS:-$(getconf _NPROCESSORS_ONLN)}
FPMEM=${FPMEM:-8000}
QMEM=${QMEM:-4000}
ver=$("$TLAMC" -version 2>&1 | head -1)
sr=$(md5of "$formal/FlintCatchupSR.tla")
[ "$sr" = a202f0f8 ] || { echo "run: FlintCatchupSR.tla is $sr, want a202f0f8" >&2; exit 1; }
gap=$(md5of FlintCatchupSRGap.tla)
mkdir -p logs work
[ $# -gt 0 ] || set -- cfg/*.cfg
for c in "$@"; do
    n=$(basename "$c" .cfg)
    w=work/$n
    rm -rf "$w" && mkdir -p "$w"
    cp "$formal/FlintCatchupSR.tla" FlintCatchupSRGap.tla "$c" "$w/"
    cm=$(md5of "$c")
    echo "RUN $n $(date -u +%FT%TZ) $(hostname -s) | $ver | FlintCatchupSR a202f0f8 FlintCatchupSRGap $gap cfg $cm | -compile -workers $WORKERS" >> runs.out
    t0=$(date +%s)
    set +e
    (cd "$w" && nice -n 5 "$TLAMC" -compile -workers "$WORKERS" -fpmem "$FPMEM" -queue-mem "$QMEM" -metadir "$here/$w/meta" -config "$n.cfg" FlintCatchupSRGap.tla) > "logs/$n.log" 2>&1
    rc=$?
    set -e
    rm -rf "$w/meta"
    res=$(grep -m1 -E "No error has been found|is violated|^Error" "logs/$n.log" || echo "rc $rc, read the log")
    size=$(grep -oE "[0-9]+ states generated, [0-9]+ distinct states found\. Depth [0-9]+" "logs/$n.log" | tail -1 || true)
    echo "DONE $n rc=$rc wall=$(( $(date +%s) - t0 ))s | $size | $res" | tee -a runs.out
done
