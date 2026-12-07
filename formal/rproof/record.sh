#!/usr/bin/env bash
# record.sh PROOF TAG P RANGE...: the record run of a generated record proof: each RANGE (BL-EL, cut at part or lemma
# boundaries) is a fresh tlapm job TAG-BL-EL on the host (rcheck.sh: a new job directory, so no fingerprints), at most P
# at once; every job's RESULT line, and every obligation not proved, go to TAG.record here, with the proof's md5.
#   python3 formal/gen-FlintCatchupRProof.py /tmp/rp/final.tla
#   MEMMAX=24G formal/rproof/record.sh /tmp/rp/final.tla rec1 3 1-819 820-1413 ...
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
p=${1:?usage: record.sh PROOF TAG P RANGE...}; tag=${2:?}; par=${3:?}; shift 3
md5of() { if command -v md5sum >/dev/null 2>&1; then md5sum < "$1" | cut -c1-8; else md5 -q "$1" | cut -c1-8; fi; }
out=$here/$tag.record
echo "RECORD $tag $(date -u +%FT%TZ) | FlintCatchupRProof $(md5of "$p") FlintCatchupRInd $(md5of "$here/../FlintCatchupRInd.tla") FlintCatchupSG $(md5of "$here/../FlintCatchupSG.tla") | ranges $* | parallel $par" | tee -a "$out"
printf '%s\n' "$@" | xargs -P "$par" -I{} sh -c 'r={}; "$0" "$1" "$2-${r%-*}-${r#*-}" "${THREADS:-4}" "${r%-*}" "${r#*-}" > "$3.$2-${r%-*}" 2>&1; cat "$3.$2-${r%-*}"' "$here/rcheck.sh" "$p" "$tag" "/tmp/record" | tee -a "$out"
echo "RECORD-END $tag $(date -u +%FT%TZ)" | tee -a "$out"
