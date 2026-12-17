#!/usr/bin/env python3
"""One line per state of a tla-mc counterexample: the variables that changed.

    trace.py LOG [VAR ...]     (no VAR: every variable that ever changes)
"""
import re
import sys

log = open(sys.argv[1]).read()
want = set(sys.argv[2:])
states = []
for block in re.split(r'^State \d+:.*$', log, flags=re.M)[1:]:
    vals = {}
    for m in re.finditer(r'^/\\ (\w+) = (.*?)(?=^/\\ |\Z|^\s*$)', block, flags=re.M | re.S):
        vals[m.group(1)] = ' '.join(m.group(2).split())
    states.append(vals)
prev = {}
for i, s in enumerate(states, 1):
    changed = {k: v for k, v in s.items() if prev.get(k) != v and (not want or k in want)}
    if i == 1:
        changed = {k: v for k, v in s.items() if not want or k in want}
    print(f"{i:2}: " + "  ".join(f"{k}={v}" for k, v in changed.items()))
    prev = s
