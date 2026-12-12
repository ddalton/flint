#!/usr/bin/env python3
"""A three-replica Flint block volume: the one picture the restart drills and the benchmark share.

    python3 docs/architecture/csi/replicated-volume.py         # writes csi/flint-replicated-volume.svg
    python3 docs/architecture/csi/replicated-volume.py --png   # and the 2x PNG (Chrome), for Medium and Docs

Drawn with the deck's kit (diagrams.py), imported, not copied. That kit's colours mean WHICH FRONT END,
and the CSI block driver is not one, so everything here is neutral: solid ink arrows carry data, dashed
grey arrows carry control. The type is larger than the deck's because this figure is read at a blog's
column width (about 700 px), not on an A3 page.

Every claim on it was checked, 2026-12-12, against the code or a counter:
  - the node pod runs two containers, the node agent (flint-csi-driver) and spdk-tgt:
    flint-csi-driver-chart/templates/node.yaml
  - the application's kernel NVMe/TCP connection goes to the local target over loopback:
    limits1 (bench/results/2026-12-12-ec2-limits) hold-work/f0x6-queues.txt, traddr=127.0.0.1
  - the RAID1 runs on the application's node, over the local replica and two NVMe-oF/TCP legs:
    the same run's SPDK bdev_get_iostat (raid_pvc-..., the local lvol, nvme_nqn_..._1n1 / _2n1)
  - writes reach all three disks: the same run, 49,085 MB written on each of the three disks
  - reads go to the leg with the fewest read blocks outstanding (ties: the lowest index), unpatched SPDK:
    module/bdev/raid/raid1.c raid1_channel_next_read_base_bdev; at 4 x QD32 the local disk served 48%
  - the node agent stages the volume and repairs its RAID: tests/chaos/drills/phase2.sh (2.11 comment)
"""
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, ".."))
import diagrams as kit  # noqa: E402  the deck's kit, imported, not copied

NAME = "flint-replicated-volume"
W, H = 1236, 860
M = 28
IN = 18                                        # the nodes' inset inside the cluster box


def big(s):
    """The deck's grammar at a blog's column width."""
    s.fs.update(t1=26, t2=18, t3=16, t4=15.5, t4b=15.5, mono=14, cap=12.5, on=16)
    s.lh.update(t4=21, t4b=21, mono=20, t3=21)
    return s


def ink(s, x1, y1, x2, y2, both=False):
    ms = ' marker-start="url(#a-ink)"' if both else ""
    s.add(f'<line class="l-ink" x1="{x1:.0f}" y1="{y1:.0f}" x2="{x2:.0f}" y2="{y2:.0f}"{ms} marker-end="url(#a-ink)"/>')


def lab(s, x, y, text):
    """A bold label centred on (x, y) with a white halo tall enough for this type size."""
    w = kit.est(text, s.fs["t4b"], True) + 14
    s.rect(x - w / 2, y - 15, w, 22, "halo", rx=4)
    s.text(x, y, text, "t4b", "middle")


def disk(s, x, y, w):
    s.box(x, y, w, 44, tone="s3")
    s.text(x + w / 2, y + 28, "NVMe disk", "t3b", "middle")


def node_pod(s, x, y, w, h, target_left, replica, raid=False):
    """A flint-csi-node pod: the node agent beside the SPDK target, which holds the replica (and, on the
    application's node, the RAID1 above it). Returns the target card (x, y, w, h)."""
    s.box(x, y, w, h, tone="panel")
    s.text(x + 16, y + 26, "flint-csi-node pod", "t2")
    aw = 156
    tw = w - aw - 44
    if target_left:
        tx, axx = x + 14, x + 14 + tw + 16
    else:
        axx, tx = x + 14, x + 14 + aw + 16
    ty, th = y + 42, h - 56
    s.card(axx, ty, aw, 110, "Node agent", ["stages the volume, repairs its RAID"])
    s.card(tx, ty, tw, th, "SPDK target", ["polls its own CPU cores"])
    # agent -> target: RPC (control)
    if target_left:
        s.arrow(axx, ty + 56, tx + tw, ty + 56, dashed=True)
    else:
        s.arrow(axx + aw, ty + 56, tx, ty + 56, dashed=True)
    rb = (tx + 16, ty + th - 60, tw - 32, 44)
    s.box(*rb)
    s.text(rb[0] + rb[2] / 2, rb[1] + 28, replica, "t3b", "middle")
    if raid:
        r = (tx + 16, ty + 62, tw - 32, 50)
        s.box(*r)
        s.text(r[0] + r[2] / 2, r[1] + 31, "RAID1", "t2", "middle")
        ink(s, r[0] + r[2] / 2, r[1] + r[3], r[0] + r[2] / 2, rb[1] - 4)
        return (tx, ty, tw, th), r
    return (tx, ty, tw, th), None


def figure():
    s = big(kit.SVG(W, H, "A three-replica Flint volume on three nodes. On the application's node, the application reaches "
                          "Flint's SPDK target through the kernel's NVMe/TCP initiator over loopback; the target's RAID1 "
                          "writes every block to the local replica and, over NVMe-oF/TCP, to the replicas on the other two "
                          "nodes, and sends each read to the replica with the fewest reads in flight. On every node a "
                          "flint-csi-node pod runs the node agent and the SPDK target; each replica sits on that node's NVMe disk."))
    s.text(M, 46, "A three-replica Flint volume", "t1")
    s.text(M, 76, "Three nodes, one replica on each. The RAID1 runs on the node that runs the application.", "t4")

    top, gap = 140, 16
    rh = 300                                   # a replica node's group
    gh = 2 * rh + gap                          # the application's node spans both
    disk_y = lambda gy, h: gy + h - 60         # every disk row sits 60 px above its group's bottom

    # ── the cluster: one box around the three nodes ──────────────────────
    cy0, ch = 100, (top - 100) + gh + IN
    s.add(f'<rect x="{M}" y="{cy0}" width="{W - 2 * M}" height="{ch}" rx="12" fill="none" stroke="{kit.LINE}" stroke-width="1.8"/>')
    s.text(M + 16, cy0 + 25, "KUBERNETES CLUSTER", "cap")
    s.text(M + 16 + kit.est("KUBERNETES CLUSTER", s.fs["cap"], True) * 1.12 + 10, cy0 + 25,
           "three nodes, each one a storage node", "t4")

    # ── node 1: the application's node, the RAID host ─────────────────────
    gx, gw = M + IN, 556
    s.group(gx, top, gw, gh, "node 1", "the application's node (the RAID host)")
    ax, aw = gx + 20, gw - 40
    s.card(ax, top + 40, aw, 80, "Application pod", ["PostgreSQL in the drills, fio in the benchmark"])
    py, ph = top + 196, 268
    ink(s, ax + aw / 2, top + 124, ax + aw / 2, py - 6)
    lab(s, ax + aw / 2, top + 164, "kernel NVMe/TCP, over loopback")
    (tx, ty, tw, th), raid = node_pod(s, ax, py, aw, ph, target_left=False, replica="replica 1", raid=True)
    dy = disk_y(top, gh)
    disk(s, ax, dy, aw)
    ink(s, tx + tw / 2, ty + th, tx + tw / 2, dy - 4)
    rx, ry = raid[0] + raid[2], raid[1] + raid[3] / 2

    # ── nodes 2 and 3: replica nodes, the target facing node 1 ──────────────
    ox = gx + gw + 64
    ow = W - ox - M - IN
    for i in range(2):
        oy = top + i * (rh + gap)
        s.group(ox, oy, ow, rh, f"node {i + 2}", "a replica node")
        (qx, qy, qw, qh), _ = node_pod(s, ox + 20, oy + 40, ow - 40, 184, target_left=True, replica=f"replica {i + 2}")
        dy2 = disk_y(oy, rh)
        disk(s, ox + 20, dy2, ow - 40)
        ink(s, qx + qw / 2, qy + qh, qx + qw / 2, dy2 - 4)
        # the RAID1 leg: NVMe-oF/TCP, both ways (writes out, reads back), into the target's left edge
        ey = qy + qh / 2 + 8
        c1x, c2x = rx + 120, qx - 120
        s.add(f'<path class="l-ink" d="M{rx + 4:.0f},{ry:.0f} C{c1x:.0f},{ry:.0f} {c2x:.0f},{ey:.0f} {qx - 4:.0f},{ey:.0f}" '
              f'marker-start="url(#a-ink)" marker-end="url(#a-ink)"/>')
        # label at the curve's midpoint (t = 0.5 of a cubic Bezier)
        mx = (rx + 3 * c1x + 3 * c2x + qx) / 8
        my = (ry + 3 * ry + 3 * ey + ey) / 8
        lab(s, mx, my + 5, "NVMe-oF/TCP")

    # ── what the arrows carry ────────────────────────────────────────────
    ny = cy0 + ch + 34
    s.text(M, ny, "Writes: every block goes to all three replicas.", "t4b")
    s.text(M, ny + 24, "Reads: each goes to the replica with the fewest reads in flight, so under load the other nodes serve some.", "t4b")
    s.legend(M, ny + 56, [("data", "data path"), ("ctl", "control (RPC)")])
    s.h = ny + 70
    return s


def main():
    s = figure()
    svg = os.path.join(HERE, NAME + ".svg")
    open(svg, "w", encoding="utf-8").write(s.render())
    print(f"  wrote csi/{NAME}.svg ({s.w} x {s.h})")
    if kit.OVERFLOWS:
        print("\n".join("  OVERFLOW " + o for o in kit.OVERFLOWS), file=sys.stderr)
        sys.exit(1)
    if "--png" in sys.argv:
        chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        if not os.path.exists(chrome):
            chrome = "google-chrome"
        png = os.path.join(HERE, NAME + ".png")
        subprocess.run([chrome, "--headless", "--disable-gpu", "--force-device-scale-factor=2",
                        "--default-background-color=FFFFFF", f"--window-size={s.w},{int(s.h)}",
                        f"--screenshot={png}", "file://" + svg], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        print(f"  wrote csi/{NAME}.png")


if __name__ == "__main__":
    main()
