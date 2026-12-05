#!/usr/bin/env bash
# run.sh: rev 19's cfgs on one machine. Each named cfg (default: all of cfg/) through tla-mc in a
# fresh work/NAME/ with formal/FlintCatchupSG.tla and this directory's wrappers copied in; the
# spec is the cfg's "\* spec:" line. One RUN and one DONE line a cfg in runs.out, with every
# input's md5; logs in logs/ (gitignored).
#   TLAMC=... WORKERS=40 [COMPILE=0] [BIN=dir] ./run.sh [cfg/NAME.cfg ...]
# BIN: a directory of checkers build.sh made on another node (bin/NAME, a node with no C
# compiler: vc0131, vc0132); a cfg with one there runs it instead of tla-mc -compile.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
formal=$(cd "$here/../.." && pwd)
cd "$here"
# rev 19 as these runs had it (fafc96dc); formal/FlintCatchupSG.tla is rev 20 from 2026-12-05
SG=$here/rev19/FlintCatchupSG.tla
[ -f "$SG" ] || SG=$formal/FlintCatchupSG.tla
md5of() { if command -v md5sum >/dev/null 2>&1; then md5sum < "$1" | cut -c1-8; else md5 -q "$1" | cut -c1-8; fi; }
TLAMC=${TLAMC:-tla-mc}
WORKERS=${WORKERS:-$(getconf _NPROCESSORS_ONLN)}
FPMEM=${FPMEM:-16000}
QMEM=${QMEM:-8000}
COMPILE=${COMPILE:-1}
META=${META:-/tmp/ddalton-sg}   # spill: a large disk (the nodes' /home is 37 GB)
ver=$("$TLAMC" -version 2>&1 | head -1)
sg=$(md5of "$SG")
mkdir -p logs work
[ $# -gt 0 ] || set -- cfg/*.cfg
for c in "$@"; do
    n=$(basename "$c" .cfg)
    spec=$(sed -n 's/^\\\* spec: \([A-Za-z0-9]*\.tla\).*/\1/p' "$c" | head -1)
    expect=$(sed -n 's/^\\\* expect: //p' "$c" | head -1)
    w=work/$n
    rm -rf "$w" && mkdir -p "$w"
    cp "$SG" ./*.tla "$c" "$w/"
    inputs="FlintCatchupSG $sg cfg $(md5of "$c")"
    [ "$spec" = FlintCatchupSG.tla ] || inputs="$inputs $spec $(md5of "$spec")"
    rm -rf "$META/$n" && mkdir -p "$META/$n"
    flags=(-workers "$WORKERS" -fpmem "$FPMEM" -queue-mem "$QMEM" -metadir "$META/$n")
    exe=$TLAMC how=$ver
    if [ -n "${BIN:-}" ] && [ -x "$BIN/$n" ]; then
        exe=$(cd "$BIN" && pwd)/$n how="$ver, checker built by build.sh ($(md5of "$BIN/$n"), $(cat "$BIN/$n.from" 2>/dev/null))"
    elif [ "$COMPILE" = 1 ]; then
        flags=(-compile "${flags[@]}")
    fi
    echo "RUN $n $(date -u +%FT%TZ) $(hostname -s) | $how | $inputs | ${flags[*]} $spec | expect $expect" >> runs.out
    t0=$(date +%s)
    set +e
    (cd "$w" && nice -n 5 "$exe" "${flags[@]}" -config "$n.cfg" "$spec") > "logs/$n.log" 2>&1
    rc=$?
    set -e
    rm -rf "$META/$n"
    res=$(grep -m1 -E "No error has been found|is violated|^Error" "logs/$n.log" || echo "rc $rc, read the log")
    size=$(grep -oE "[0-9]+ states generated, [0-9]+ distinct states found\. Depth [0-9]+" "logs/$n.log" | tail -1 || true)
    echo "DONE $n rc=$rc wall=$(( $(date +%s) - t0 ))s | $size | $res | expect $expect" | tee -a runs.out
done
