#!/usr/bin/env bash
# Verify a ux driver directory against its MANIFEST.sha256. Read-only: it writes nothing.
#
#   dev/improve/driver-manifest-check.sh <dir>
#
# It passes when every line of <dir>/MANIFEST.sha256 checks OK under `sha256sum -c`, and the .mjs files in <dir> are
# exactly the .mjs files that the MANIFEST lists. It prints one line on stderr per failing file, then exits 1, and on
# success it prints `<OK entries>/<entries>` on stdout and exits 0. A usage error exits 2.
#
# The round's first step and the install's preflight and post-install check run it on host3, against
# ~/improve/ux/drivers and the staged batches under ~/improve/ux/.
set -uo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: driver-manifest-check.sh <dir>" >&2
  exit 2
fi
dir=$1
manifest="$dir/MANIFEST.sha256"
if [[ ! -f $manifest ]]; then
  printf 'driver-manifest-check: %s has no MANIFEST.sha256\n' "$dir" >&2
  exit 1
fi

failures=0
fail() {
  printf 'driver-manifest-check: %s\n' "$*" >&2
  failures=$((failures + 1))
}

# Every listed file must check OK. sha256sum prints one line per file; each line that does not end in ": OK" names a
# failing file, or the summary that sha256sum prints for them.
sums=$(cd -- "$dir" && sha256sum -c -- MANIFEST.sha256 2>&1)
sums_rc=$?
if (( sums_rc != 0 )); then
  while IFS= read -r line; do
    [[ $line == *': OK' ]] || fail "$line"
  done <<<"$sums"
fi
entries=$(grep -c . "$manifest")
ok_entries=$(grep -c ': OK$' <<<"$sums")

# The .mjs files on disk and in the MANIFEST must be the same set.
mapfile -t listed < <(sed -E 's/^[0-9a-fA-F]+ [ *]//' "$manifest" | grep -E '\.mjs$' | sort)
mapfile -t present < <(cd -- "$dir" && for f in *.mjs; do [[ -f $f ]] && printf '%s\n' "$f"; done | sort)
declare -A listed_set=()
for name in "${listed[@]}"; do listed_set[$name]=1; done
declare -A present_set=()
for name in "${present[@]}"; do present_set[$name]=1; done
for name in "${listed[@]}"; do
  [[ -n ${present_set[$name]:-} ]] || fail "$name: listed in MANIFEST.sha256 but missing from $dir"
done
for name in "${present[@]}"; do
  [[ -n ${listed_set[$name]:-} ]] || fail "$name: in $dir but not listed in MANIFEST.sha256"
done

if (( failures > 0 )); then
  exit 1
fi
printf '%s/%s\n' "$ok_entries" "$entries"
