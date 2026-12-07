#!/usr/bin/env bash
# rcheck.sh PROOF NAME THREADS [BL EL]: check a generated record proof (gen-FlintCatchupRProof.py's output) on the
# tlapm host, from this Mac: PROOF and the modules it reads (formal/FlintCatchupSG.tla, formal/FlintCatchupRInd.tla)
# go to the host's /root/catchup/rproof/src-NAME/, rjob.sh runs tlapm there (a fresh job NAME, never reused), and
# this prints its RESULT line, then every failed obligation: its location and its text. BL EL: the line range.
#   RPROOF_PARTS=10-ty,20-ty,30-ty,40-ind,52-path python3 formal/gen-FlintCatchupRProof.py /tmp/x/rp.tla
#   formal/rproof/rcheck.sh /tmp/x/rp.tla path3 4 2100 2400
# Environment: MEMMAX (default 12G), STRETCH (default 5), HOST (default root@troveval.vpc.eng.cloudera.com).
set -euo pipefail
formal=$(cd "$(dirname "$0")/.." && pwd)
p=${1:?usage: rcheck.sh PROOF NAME THREADS [BL EL]}
n=${2:?give a job NAME}
t=${3:-4}
H=${HOST:-root@troveval.vpc.eng.cloudera.com}
[[ $n =~ ^[A-Za-z0-9_-]+$ ]] || { echo "rcheck: NAME must be letters, digits, - or _" >&2; exit 2; }
d=$(mktemp -d)
cp "$p" "$d/FlintCatchupRProof.tla"
cp "$formal/FlintCatchupSG.tla" "$formal/FlintCatchupRInd.tla" "$d/"
COPYFILE_DISABLE=1 tar -C "$d" -czf - . | ssh -o BatchMode=yes "$H" "set -e; cd /root/catchup/rproof && [ ! -e jobs/$n ] && rm -rf src-$n && mkdir src-$n && tar -C src-$n --warning=no-unknown-keyword -xzf -"
rm -rf "$d"
# the job first (its stdin closed: tlapm must not eat the script below), then the failed obligations' text
ssh -o BatchMode=yes "$H" "cd /root/catchup/rproof && SRC=src-$n MEMMAX=${MEMMAX:-12G} STRETCH=${STRETCH:-5} ./rjob.sh $n $t ${4:-} ${5:-} < /dev/null | tail -1; rm -rf src-$n"
ssh -o BatchMode=yes "$H" "cd /root/catchup/rproof && python3 - jobs/$n/tlapm.out" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
st, obl = {}, {}
for bl in re.findall(r"@!!BEGIN\n(.*?)@!!END", t, re.S):
    d = dict(re.findall(r"@!!(\w+):(.*)", bl))
    if d.get("type") != "obligation" or "id" not in d:
        continue
    if st.get(d["id"], ("", ""))[0] not in ("proved", "trivial"):
        st[d["id"]] = (d.get("status"), d.get("loc", "?"))
    m = re.search(r"@!!obl:(.*)", bl, re.S)
    if m:
        obl[d["id"]] = m.group(1).strip()
if not st:
    # no obligation at all: a parse or semantic error (tlapm's rc 3), or an empty range; show tlapm's own words
    lines = [l for l in t.splitlines() if not l.startswith('@!!')]
    bad = [i for i, l in enumerate(lines) if re.search(r'error|Unknown|unknown operator|could not|Could not|expected', l)]
    for i in bad[:3]:
        print('TLAPM SAYS: ' + ' | '.join(lines[max(0, i - 2):i + 4])[:1500])
    if not bad:
        print('NO OBLIGATIONS in the range (an empty range, or see jobs/NAME/tlapm.out)')
for i, (s, loc) in sorted(st.items(), key=lambda kv: [int(x) for x in re.findall(r"\d+", kv[1][1])[:2]]):
    if s not in ("proved", "trivial"):
        print("NOT PROVED", loc, s)
        if i in obl:
            print("  " + obl[i][:4000].replace("\n", "\n  "))
PY
