#!/usr/bin/env bash
# Verify a ux driver directory against its MANIFEST.sha256. Read-only: it writes nothing.
#
#   dev/improve/driver-manifest-check.sh <dir>
#
# It passes when every line of <dir>/MANIFEST.sha256 checks OK under `sha256sum -c`, the .mjs files in <dir> are
# exactly the .mjs files that the MANIFEST lists, and every relative import (`./` or `../`) in a .mjs file of <dir>
# names a file that exists, so each driver can load its imports. It prints one line on stderr per failing file or
# missing import, then exits 1; on success it prints `<OK entries>/<entries>` on stdout and exits 0. A usage error
# exits 2.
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

# Every relative import of a .mjs file must name an existing file, or the driver cannot load. The scan is python3,
# because host3's login shell has no node. It reads the files and writes nothing; it prints one line per missing import.
imports=$(python3 -I - "$dir" "${present[@]}" <<'PY'
import os
import re
import sys

# One token per match. The comment alternative comes first, so `//` and `/*` inside a string or a regex literal are
# not read as comments. The regex alternative is tried only where regex_may_start allows one.
LEX = re.compile(
    r'''
    (?P<comment>//[^\n]*|/\*.*?(?:\*/|\Z))
    |(?P<str>'(?:\\.|[^'\\\n])*'?|"(?:\\.|[^"\\\n])*"?)
    |(?P<tmpl>`(?:\\.|[^`\\])*`?)
    |(?P<regex>/(?:\\.|\[(?:\\.|[^\]\\\n])*\]|[^/\\\[\n])+/[A-Za-z]*)
    |(?P<word>[\w$]+)
    |(?P<space>\s+)
    |(?P<other>.)
    ''',
    re.VERBOSE | re.DOTALL,
)

# A slash starts a regex literal after these punctuators and keywords; after any other token it is a division.
REGEX_AFTER_PUNCT = set('(,=:[!&|?{};+-*%<>~^')
REGEX_AFTER_WORD = {'await', 'case', 'delete', 'do', 'else', 'in', 'instanceof', 'new', 'of', 'return', 'throw',
                    'typeof', 'void', 'yield'}


def regex_may_start(prev):
  if not prev:
    return True
  last = prev[-1]
  if last[0] in '\'"`':
    return False
  if last[0].isalnum() or last[0] in '_$':
    return last in REGEX_AFTER_WORD
  return last in REGEX_AFTER_PUNCT


def relative_specs(src):
  """Returns the relative import specifiers of src in source order.

  A specifier is a quoted literal right after `from` (import and export), after `import`, or after `import(`.
  Comments are skipped, and no string or template body is read as code.
  """
  specs = []
  prev = []  # the last two code tokens
  pos = 0
  while pos < len(src):
    match = LEX.match(src, pos)
    kind = match.lastgroup
    text = match.group(kind)
    if kind == 'regex' and not regex_may_start(prev):
      kind, text = 'other', src[pos]
    pos += len(text)
    if kind in ('comment', 'space'):
      continue
    if kind == 'str' and (prev[-1:] == ['from'] or prev[-1:] == ['import'] or prev[-2:] == ['import', '(']):
      spec = text[1:-1]
      if spec.startswith(('./', '../')):
        specs.append(spec)
    prev = (prev + [text])[-2:]
  return specs


def main(directory, names):
  for name in names:
    with open(os.path.join(directory, name), encoding='utf-8', errors='replace') as handle:
      src = handle.read()
    for spec in dict.fromkeys(relative_specs(src)):
      if not os.path.isfile(os.path.normpath(os.path.join(directory, spec))):
        print(f'{name} imports {spec}, which does not exist')


main(sys.argv[1], sys.argv[2:])
PY
) || { printf 'driver-manifest-check: could not scan the imports of the .mjs files in %s\n' "$dir" >&2; exit 1; }
if [[ -n $imports ]]; then
  while IFS= read -r line; do fail "$line"; done <<<"$imports"
fi

if (( failures > 0 )); then
  exit 1
fi
printf '%s/%s\n' "$ok_entries" "$entries"
