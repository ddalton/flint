#!/usr/bin/env bash
# Checks every config in the current directory (or the ones named) and
# compares each verdict with the config's "\* expect:" line: "pass", the
# invariant that must fail, "Temporal" for a PROPERTY that must fail, or several
# joined by " or " (with many workers, a planted bug that breaks more than one
# invariant can report any of them). A config's "\* spec:" line names its spec;
# without one, the only .tla file in the directory is used.
#
#   cd <model dir> && path/to/check.sh [-workers N] [CONFIG.cfg ...]
#
# Needs tla-mc (cargo install tla-mc) and, for -compile, cargo and a C
# toolchain. Logs go to results/.
set -euo pipefail

workers=()
if [[ "${1:-}" == "-workers" ]]; then
  workers=(-workers "$2")
  shift 2
fi
configs=("$@")
if [[ ${#configs[@]} -eq 0 ]]; then
  configs=(*.cfg)
fi

specs=(*.tla)
default_spec=""
if [[ ${#specs[@]} -eq 1 ]]; then
  default_spec="${specs[0]}"
fi

mkdir -p results
failed=0
for cfg in "${configs[@]}"; do
  name="${cfg%.cfg}"
  expect="$(sed -n 's/^\\\* expect: //p' "$cfg")"
  spec="$(sed -n 's/^\\\* spec: //p' "$cfg")"
  spec="${spec:-$default_spec}"
  if [[ -z "$expect" || -z "$spec" ]]; then
    echo "FAIL  ${name}: needs an expect line, and a spec line when there are several specs"
    failed=1
    continue
  fi
  log="results/${name}.log"
  set +e
  # ${workers[@]+...}: bash 3.2 (macOS) treats an empty array as unbound under set -u.
  tla-mc -compile ${workers[@]+"${workers[@]}"} -config "$cfg" "$spec" >"$log" 2>&1
  rc=$?
  set -e
  if [[ $rc -eq 0 ]]; then
    got=pass
  elif [[ $rc -eq 12 ]]; then
    got="$(sed -n 's/^Error: Invariant \([A-Za-z0-9_]*\) is violated.*/\1/p; s/^Error: Temporal properties were violated.*/Temporal/p' "$log" | head -1)"
  else
    got="error (exit $rc)"
  fi
  states="$(grep -Eo '[0-9]+ distinct states found' "$log" | head -1 || true)"
  if [[ " or ${expect} or " == *" or ${got} or "* ]]; then
    echo "ok    ${name}: ${got} (${states})"
  else
    echo "FAIL  ${name}: expected ${expect}, got ${got} (see ${log})"
    failed=1
  fi
done
exit $failed
