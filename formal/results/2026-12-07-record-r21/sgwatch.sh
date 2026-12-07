#!/bin/sh
# sgwatch.sh PGID [FLOOR]: when the node has under FLOOR GB available (default 12), stop the
# batch's current checker (the process in group PGID with -metadir on its command line), not
# the batch: run.sh records that run (rc 143) and goes on to the next. Samples every 10 min
# into sgwatch.log here. A batch starts it on itself: sh ./sgwatch.sh $$ 12 &
pg=$1 floor=${2:-12} i=0 log=$(dirname "$0")/sgwatch.log
while kill -0 -- "-$pg" 2>/dev/null; do
    a=$(awk '/MemAvailable/{print int($2/1048576)}' /proc/meminfo)
    s=$(ps -o rss= -g "$pg" | awk '{s+=$1} END {print int(s/1048576)}')
    [ $((i % 60)) = 0 ] && echo "$(date -u +%FT%TZ) $(hostname -s) avail ${a}G batch ${s}G" >> "$log"
    if [ "$a" -lt "$floor" ]; then
        echo "$(date -u +%FT%TZ) STOP: avail ${a}G (floor ${floor}G), batch ${s}G: $(pgrep -g "$pg" -f -- -metadir | tr '\n' ' ')" >> "$log"
        pkill -TERM -g "$pg" -f -- -metadir
        sleep 60
    fi
    i=$((i + 1))
    sleep 10
done
echo "$(date -u +%FT%TZ) end" >> "$log"
