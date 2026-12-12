#!/usr/bin/env python3
"""The restart-drills article's chart: the longest commit pause in each drill, two gate runs on Flint 1.67.0.

    python3 docs/articles/2026-12-restart-drills/commit-pauses.py         # writes commit-pauses.svg
    python3 docs/articles/2026-12-restart-drills/commit-pauses.py --png   # and a 2x PNG (Chrome)

The numbers are `stall_s` from the two full restart-gate runs of 2026-12-12 (EC2, 3 x i4i.2xlarge, Flint 1.67.0;
tests/chaos/restart-gate.sh, results.csv): the longest gap between two consecutive acknowledged commits in the
Postgres ledger during each drill. Drill 2.13 runs a raw block volume with no Postgres, so it has no stall_s.
Run 2 is the run that passed all 16 drill runs; run 1 failed the gate on its own ordering (fixed since) but every
one of its drills passed, so both are drawn.

Colour: run 2 is the one blue; run 1 is a gray with the same lightness band, smaller, behind it. The pair passes the
dataviz validator's CVD, normal-vision and contrast checks; its chroma check flags the gray as reading gray, which is
the point: run 1 is context. The article repeats the numbers as a table, so nothing rests on colour alone.
"""
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
NAME = "commit-pauses"

# drill, what it breaks, run 1 s, run 2 s
ROWS = [
    ("2.2a", "RAID host's target killed", 15, 15),
    ("1.9", "target on the Postgres node killed", 27, 27),
    ("1.9 again", "same, in restart back-off", 38, 42),
    ("2.7", "both remote replicas' targets killed", 6, 5),
    ("2.11", "node pods killed on all three nodes", 138, 138),
    ("2.12", "restart, then a replica cut off", 77, 73),
    ("2.12 again", "restart, then a replica cut off", 133, 106),
    ("212L", "2.12, then the copy source killed", 82, 108),
    ("2.14", "application's node partitioned", 117, 128),
    ("3.1", "NFS server moved to another node", 20, 24),
    ("3.2", "NFS server pod deleted", 31, 40),
    ("3.3a", "target under the NFS server killed", 35, 14),
    ("3.8", "ten rounds of NFS churn", 21, 23),
    ("3.3a again", "target under the NFS server killed", 26, 26),
]

INK, INK2, MUTE, GRID = "#0f172a", "#334155", "#64748b", "#e2e8f0"
RUN1, RUN2, REF = "#7c8799", "#1f5fae", "#94a3b8"
FONT = '"Helvetica Neue",Helvetica,Arial,sans-serif'


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def svg():
    rows = sorted(ROWS, key=lambda r: -r[3])
    W, left, right, y0, rh, vmax = 860, 360, 800, 132, 30, 150
    H = y0 + len(rows) * rh + 54
    x = lambda v: left + v / vmax * (right - left)
    allv = [v for r in ROWS for v in r[2:]]
    lo, hi = min(allv), max(allv)
    o = []
    t = lambda xx, yy, s, size=14, fill=INK, weight=400, anchor="start": o.append(
        f'<text x="{xx:.0f}" y="{yy:.0f}" font-size="{size}" font-weight="{weight}" fill="{fill}" '
        f'text-anchor="{anchor}">{esc(s)}</text>')
    t(0, 26, f"No acknowledged commit lost: the longest pause per drill ranged from {lo} s to {hi} s", 19, INK, 600)
    t(0, 52, "Seconds between consecutive acknowledged commits, two full restart-gate runs on Flint 1.67.0", 14, MUTE)
    # legend
    o.append(f'<circle cx="7" cy="80" r="5.5" fill="{RUN1}"/>')
    t(18, 85, "gate run 1", 14, INK2)
    o.append(f'<circle cx="117" cy="80" r="7" fill="{RUN2}" stroke="#ffffff" stroke-width="2"/>')
    t(130, 85, "gate run 2 (passed all 16 drill runs)", 14, INK2)
    # axis and grid
    for v in (0, 30, 60, 90, 120, 150):
        o.append(f'<line x1="{x(v):.0f}" x2="{x(v):.0f}" y1="{y0 - 6}" y2="{H - 42}" stroke="{GRID}" stroke-width="1"/>')
        t(x(v), H - 24, str(v), 13, MUTE, anchor="middle")
    t(right, H - 6, "seconds", 13, MUTE, anchor="end")
    # the 20 s bound that shipped Aug-Oct 2026
    o.append(f'<line x1="{x(20):.0f}" x2="{x(20):.0f}" y1="{y0 - 26}" y2="{H - 42}" stroke="{REF}" stroke-width="1.5" stroke-dasharray="5 4"/>')
    t(x(20) + 7, y0 - 14, "20 s fail-fast bound, shipped Aug to Oct 2026", 13, INK2)
    for i, (drill, what, a, b) in enumerate(rows):
        y = y0 + i * rh + rh / 2
        t(0, y + 5, f"{drill} · {what}", 14, INK)
        o.append(f'<line x1="{x(min(a, b)):.1f}" x2="{x(max(a, b)):.1f}" y1="{y:.1f}" y2="{y:.1f}" stroke="{RUN1}" stroke-width="2"/>')
        o.append(f'<circle cx="{x(a):.1f}" cy="{y:.1f}" r="5.5" fill="{RUN1}"><title>{esc(drill)}, gate run 1: {a} s</title></circle>')
        o.append(f'<circle cx="{x(b):.1f}" cy="{y:.1f}" r="7" fill="{RUN2}" stroke="#ffffff" stroke-width="2">'
                 f'<title>{esc(drill)}, gate run 2: {b} s</title></circle>')
        if max(a, b) in (hi,) or min(a, b) in (lo,):
            v = max(a, b) if max(a, b) == hi else min(a, b)
            xx = x(max(a, b)) + 13 if v == hi else x(max(a, b)) + 13
            t(xx, y + 5, f"{v} s", 13, INK2, 600)
    label = (f"No acknowledged commit lost in two restart-gate runs on Flint 1.67.0. The longest pause between "
             f"consecutive acknowledged commits per drill ranged from {lo} s (drill 2.7) to {hi} s (drill 2.11); "
             f"most drills paused longer than the 20 s fail-fast bound that shipped from August to October 2026.")
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" role="img" '
            f'aria-label="{esc(label)}" font-family=\'{FONT}\'>\n'
            f'<rect width="{W}" height="{H}" fill="#ffffff"/>\n' + "\n".join(o) + "\n</svg>\n"), W, H


def main():
    s, W, H = svg()
    p = os.path.join(HERE, NAME + ".svg")
    open(p, "w", encoding="utf-8").write(s)
    print(f"  wrote {NAME}.svg ({W} x {H})")
    if "--png" in sys.argv:
        chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        if not os.path.exists(chrome):
            chrome = "google-chrome"
        subprocess.run([chrome, "--headless", "--disable-gpu", "--force-device-scale-factor=2",
                        "--default-background-color=FFFFFF", f"--window-size={W},{H}",
                        f"--screenshot={os.path.join(HERE, NAME + '.png')}", "file://" + p], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        print(f"  wrote {NAME}.png")


if __name__ == "__main__":
    main()
