#!/usr/bin/env bash
# rjob.sh NAME THREADS [BL EL]: one tlapm run of the record shape's proof (FlintCatchupRProof.tla), on the host that
# has tlapm (troveval: /root/catchup/rproof, tlapm bfa9468), in a memory-capped, low-weight scope, because the host
# also carries the user's kind clusters. The run gets jobs/NAME/: a fresh copy of src/*.tla (the proof and the
# modules it reads, as synced from formal/; their md5s in jobs/NAME/md5), tlapm.out, and the tally. BL EL: tlapm's
# --toolbox line range (default 0 0: the whole proof; the tally reads toolbox output). Every job starts with no
# fingerprints, so each is a fresh check of its range; never reuse a NAME.
#   ./rjob.sh ty1 16            the whole proof
#   ./rjob.sh ty2 8 1200 1450   lines 1200..1450
# Environment: TLAPM, STRETCH (default 5, as S's record), MEMMAX (default 16G), SRC (default src: the directory
# under this one the inputs are copied from; rcheck.sh gives each job its own), SLOTS (default 5: at most that many
# tlapm runs at once on the host, the rest wait for a slot, so the scopes' caps together stay inside its memory).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
n=${1:?usage: rjob.sh NAME THREADS [BL EL]}
t=${2:-8}
bl=${3:-}
el=${4:-}
TLAPM=${TLAPM:-/root/catchup/tlapm/_build/tlapm/bin/tlapm}
w=$here/jobs/$n
[ ! -e "$w" ] || { echo "rjob: job $n exists (never reuse a name)" >&2; exit 2; }
mkdir -p "$w"
cp "$here/${SRC:-src}"/*.tla "$w/"
(cd "$w" && md5sum *.tla | cut -c1-8,33- > md5)
range=(--toolbox 0 0)
[ -z "$bl" ] || range=(--toolbox "$bl" "${el:?give BL and EL}")
echo "JOB $n $(date -u +%FT%TZ) $(hostname -s) | $("$TLAPM" --version 2>&1 | head -1) | threads $t stretch ${STRETCH:-5} | ${range[*]} | $(tr '\n' ' ' < "$w/md5")" | tee -a "$here/jobs.out"
# wait for one of SLOTS slots (a lock held by fd 9 for the rest of this script, the tlapm run included)
while :; do
    for i in $(seq 1 "${SLOTS:-5}"); do
        exec 9> "$here/slot$i"
        if flock -n 9; then break 2; fi
        exec 9>&-
    done
    sleep 10
done
t0=$(date +%s)
set +e
(cd "$w" && systemd-run --scope --quiet --unit="rproof-$n" -p MemoryMax="${MEMMAX:-16G}" -p CPUWeight=20 \
    nice -n 10 "$TLAPM" "${range[@]}" --threads "$t" --stretch "${STRETCH:-5}" FlintCatchupRProof.tla > tlapm.out 2>&1)
rc=$?
# a backend tlapm started (Isabelle's poly) can outlive it and keep the scope: stop the scope with the run
systemctl stop "rproof-$n.scope" 2>/dev/null || true
systemctl reset-failed "rproof-$n.scope" 2>/dev/null || true
set -e
tally=$(python3 "$here/tlapm-tally.py" "$w/tlapm.out")
echo "$tally" > "$w/tally"
failed=$(echo "$tally" | sed -n 's/^NOT PROVED \([0-9]*\):.*/\1/p' | sort -un | tr '\n' ' ')
echo "RESULT $n rc=$rc wall=$(( $(date +%s) - t0 ))s | $(echo "$tally" | head -1) | FAILED ${failed:-none}" | tee -a "$here/jobs.out"
