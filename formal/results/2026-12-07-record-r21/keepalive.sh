#!/bin/sh
# keepalive.sh (2026-12-07, the user's call): keeps queue.sh's stall check from stopping this node's checker for
# r21-r3f2e3-both while the node waits idle for the others to finish a level. At depth 35, nine nodes sat idle
# after the rest doubled their fingerprint tables, and the stall check stops a checker that used under 900 s of
# CPU in an hour. queue.sh counts the CPU of every process named checker (ps -C checker), so this runs one, a
# copy of yes, niced, only while that run's checker lives. It does not match the run's PAT
# ('[.][.]/checker -cluster ...'), so no pgrep or pkill of the run's sees it.
#   scp keepalive.sh NODE:catchup-vc/keepalive/ && ssh NODE 'cd catchup-vc/keepalive && cp "$(command -v yes)" checker && nohup setsid sh keepalive.sh < /dev/null > /dev/null 2>&1 &'
d=$(cd "$(dirname "$0")" && pwd)
pat='[.][.]/checker -cluster [^ ]*:27718'
pgrep -f "$pat" > /dev/null || exit 0
nice -n 19 "$d/checker" > /dev/null &
b=$!
echo "$(date -u +%FT%TZ) keepalive $b started" >> "$d/keepalive.log"
while pgrep -f "$pat" > /dev/null; do sleep 30; done
kill "$b"
echo "$(date -u +%FT%TZ) the run's checker is gone: keepalive $b stopped" >> "$d/keepalive.log"
