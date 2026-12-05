#!/usr/bin/env bash
# build.sh CFG...: each cfg's compiled checker (tla-mc -codegen, then cargo) into bin/NAME, for
# run.sh BIN=bin on a node with no C compiler (vc0131, vc0132 have cargo but no cc). The inputs
# are copied as run.sh copies them; bin/NAME.from names the node and every input md5.
#   TLAMC=... WORKERS=36 FPMEM=16000 QMEM=8000 ./build.sh cfg/NAME.cfg ...
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
formal=$(cd "$here/../.." && pwd)
cd "$here"
# rev 19 as these runs had it (fafc96dc); formal/FlintCatchupSG.tla is rev 20 from 2026-12-05
SG=$here/rev19/FlintCatchupSG.tla
[ -f "$SG" ] || SG=$formal/FlintCatchupSG.tla
md5of() { if command -v md5sum >/dev/null 2>&1; then md5sum < "$1" | cut -c1-8; else md5 -q "$1" | cut -c1-8; fi; }
TLAMC=${TLAMC:-tla-mc}
WORKERS=${WORKERS:-36}
FPMEM=${FPMEM:-16000}
QMEM=${QMEM:-8000}
META=${META:-/tmp/ddalton-sg}
mkdir -p bin work/build
for c in "$@"; do
    n=$(basename "$c" .cfg)
    spec=$(sed -n 's/^\\\* spec: \([A-Za-z0-9]*\.tla\).*/\1/p' "$c" | head -1)
    w=work/build/$n
    rm -rf "$w" && mkdir -p "$w/spec"
    cp "$SG" ./*.tla "$c" "$w/spec/"
    inputs="FlintCatchupSG $(md5of "$SG") cfg $(md5of "$c")"
    [ "$spec" = FlintCatchupSG.tla ] || inputs="$inputs $spec $(md5of "$spec")"
    (cd "$w/spec" && "$TLAMC" -codegen ../gen -workers "$WORKERS" -fpmem "$FPMEM" -queue-mem "$QMEM" \
        -metadir "$META/$n" -config "$n.cfg" "$spec" &&
     cd ../gen && nice -n 5 cargo build --release --quiet &&
     cp "$(find target/release -maxdepth 1 -type f -perm -u+x -name 'tlcgen-*')" "$here/bin/$n")
    echo "$(hostname -s) $("$TLAMC" -version 2>&1 | head -1) -codegen: $inputs" > "bin/$n.from"
    echo "built bin/$n ($(md5of "bin/$n")): $inputs"
    rm -rf "$w"
done
