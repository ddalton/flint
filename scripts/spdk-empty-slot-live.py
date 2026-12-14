#!/usr/bin/env python3
"""spdk-empty-slot-live.py SOCK: series 0016 (bdev_raid_create takes "" for an empty raid1
slot) through a running spdk_tgt's JSON-RPC: the generated decoder, not bdev_raid_ut's stub.

    # a tree made by scripts/spdk-patches.sh tree + test (or any spdk_tgt built from the series)
    build/bin/spdk_tgt --no-pci --no-huge -s 1024 -m 0x1 -r /tmp/es.sock --disable-cpumask-locks &
    scripts/spdk-empty-slot-live.py /tmp/es.sock

Malloc bdevs only (no PCI, no hugepages). Checks: raid1 [A, ""] comes online with one member,
slot 1 empty (name and uuid null, sized as A) and no barrier loss; bdev_raid_add_base_bdev
fills it (a rebuild); ["", C] takes C's size, refuses a smaller base and takes one as large;
raid0 with "", raid1 with a superblock and "", and ["", ""] are refused and leave no raid;
a raid1 that names both slots is unchanged. Prints OK/FAIL lines, then E2E PASS (exit 0) or
E2E FAIL (exit 1). A target without 0016 refuses the first create: exit 3 (the control).
"""
import json, socket, sys, time

SOCK = sys.argv[1]
fails = []
_id = 0


def rpc(method, **params):
    global _id
    _id += 1
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(SOCK)
    s.sendall(json.dumps({"jsonrpc": "2.0", "id": _id, "method": method, "params": params}).encode())
    buf = b""
    while True:
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
        try:
            r = json.loads(buf)
            break
        except ValueError:
            continue
    s.close()
    return r


def check(cond, what):
    print(("OK   " if cond else "FAIL ") + what, flush=True)
    if not cond:
        fails.append(what)


def raid(name):
    r = rpc("bdev_raid_get_bdevs", category="all")
    for x in r.get("result", []):
        if x["name"] == name:
            return x
    return None


def blocks(name):
    r = rpc("bdev_get_bdevs", name=name)
    return r["result"][0]["num_blocks"] if "result" in r else None


NULL_UUID = "00000000-0000-0000-0000-000000000000"
MB = 2048  # 512-byte blocks per MiB
# small: a --no-huge target has 1 GiB, much of it in pools
SZ = {"A": 8, "B": 8, "C": 16, "D": 4, "E": 16, "F": 8, "G": 8, "H": 8}
for n, mib in SZ.items():
    r = rpc("bdev_malloc_create", name=n, num_blocks=mib * MB, block_size=512)
    assert "result" in r, r

# 1. raid1 [A, ""]: online on A, slot 1 empty as a lost member leaves it
r = rpc("bdev_raid_create", name="r1", raid_level="raid1", base_bdevs=["A", ""],
        superblock=False, membership_barrier=True)
if "result" not in r:
    print("CREATE REFUSED: %s" % json.dumps(r.get("error")), flush=True)
    print("E2E FAIL (the target refuses an empty slot)")
    sys.exit(3)
x = raid("r1")
check(x is not None and x["state"] == "online", "r1 [A, \"\"] is online: %s" % (x and x["state"]))
check(x["num_base_bdevs"] == 2 and x["num_base_bdevs_discovered"] == 1 and
      x["num_base_bdevs_operational"] == 1,
      "r1 counts: %s/%s/%s (num/discovered/operational)" %
      (x["num_base_bdevs"], x["num_base_bdevs_discovered"], x["num_base_bdevs_operational"]))
s1 = x["base_bdevs_list"][1]
check(s1["name"] is None and s1["uuid"] == NULL_UUID and s1["is_configured"] is False,
      "r1 slot 1 is empty (name null, uuid null, not configured): %s" % json.dumps(s1))
check(blocks("r1") == SZ["A"] * MB, "r1 is A's size: %s blocks" % blocks("r1"))
check(json.dumps(x.get("membership_barrier", {})).find('"lost": []') >= 0 or
      not x.get("membership_barrier", {}).get("lost"),
      "r1's barrier counts no loss: %s" % json.dumps(x.get("membership_barrier")))

# 2. the add fills the slot (a rebuild) and the raid is whole
r = rpc("bdev_raid_add_base_bdev", raid_bdev="r1", base_bdev="B")
check("result" in r, "add B to r1: %s" % json.dumps(r.get("error", "ok")))
deadline = time.time() + 60
while time.time() < deadline:
    x = raid("r1")
    if x["num_base_bdevs_discovered"] == 2 and "process" not in x:
        break
    time.sleep(0.5)
check(x["num_base_bdevs_discovered"] == 2 and x["num_base_bdevs_operational"] == 2 and "process" not in x,
      "r1 whole after the rebuild: %s/%s process=%s" %
      (x["num_base_bdevs_discovered"], x["num_base_bdevs_operational"], x.get("process")))
check(x["base_bdevs_list"][1]["name"] == "B", "slot 1 is B")

# 3. ["", C]: the empty slot takes C's size; a smaller base is refused, one as large is taken
r = rpc("bdev_raid_create", name="r2", raid_level="raid1", base_bdevs=["", "C"], superblock=False)
check("result" in r, "create r2 [\"\", C]: %s" % json.dumps(r.get("error", "ok")))
check(blocks("r2") == SZ["C"] * MB, "r2 is C's size: %s blocks" % blocks("r2"))
r = rpc("bdev_raid_add_base_bdev", raid_bdev="r2", base_bdev="D")
check("error" in r, "add D (smaller than C) to r2 is refused: %s" % json.dumps(r.get("error", "ACCEPTED")))
x = raid("r2")
check(x["base_bdevs_list"][0]["name"] is None, "r2 slot 0 still empty after the refusal")
r = rpc("bdev_raid_add_base_bdev", raid_bdev="r2", base_bdev="E")
check("result" in r, "add E (C's size) to r2: %s" % json.dumps(r.get("error", "ok")))

# 4. refusals: no constraint (raid0), a superblock, no member at all
for nm, kw in (("n0", dict(raid_level="raid0", strip_size_kb=64, base_bdevs=["F", ""])),
               ("n1", dict(raid_level="raid1", base_bdevs=["G", ""], superblock=True)),
               ("n2", dict(raid_level="raid1", base_bdevs=["", ""]))):
    r = rpc("bdev_raid_create", name=nm, **kw)
    check("error" in r and raid(nm) is None,
          "create %s %s refused, no raid left: %s" % (nm, json.dumps(kw), json.dumps(r.get("error", "ACCEPTED"))))

# 5. nothing named is unchanged: raid1 [H, F] (F free again after n0's refusal)
r = rpc("bdev_raid_create", name="r3", raid_level="raid1", base_bdevs=["H", "F"])
x = raid("r3")
check("result" in r and x["state"] == "online" and x["num_base_bdevs_operational"] == 2,
      "r3 [H, F] online with both: %s" % json.dumps(r.get("error", "ok")))

for nm in ("r1", "r2", "r3"):
    rpc("bdev_raid_delete", name=nm)
print("E2E PASS" if not fails else "E2E FAIL: %d check(s)" % len(fails), flush=True)
sys.exit(0 if not fails else 1)
