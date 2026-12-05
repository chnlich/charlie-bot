#!/usr/bin/env bash
# The disk-sweep parity check: the old cleanup program's list mode against `charliebot disk-sweep list`, on one
# snapshot, class by class. The new side's list time is gated on the reference's time in the same run.
#
#   dev/disk-sweep/parity.sh <reference-program>
#   dev/disk-sweep/parity.sh --self-test
#
# The reference runs once with no argument, which is its list mode. Before it runs, the tool confirms that the script's
# MODE assignments are exactly the default `MODE=LIST` and the `--apply` arm, and it refuses to start otherwise. Then
# `charliebot disk-sweep list` runs once from PATH. The tool deletes nothing: it never passes --apply, and it writes
# only its own scratch directory. Nothing on the daily handler's path calls it.
#
# A path that one side lists and the other does not is sorted as one of:
#   drift      one of its entries has a ctime later than the comparison start (D4). Not counted as a difference.
#   D1         a config source names the path: the reference guard keeps it on the new side. Trigger records are not
#              read here, so a path a trigger names is reported as a mismatch.
#   D5         a name-matched rebuildable entry with neither pyvenv.cfg nor .git: the narrowed class 3.
#   D6         its tree holds a socket file, which the new side's socket guard keeps.
#   D9         a transcript whose own mtime and its unit's newest mtime fall on different sides of the age line.
#   mismatch   anything else. Exits 1.
# Not compared: class improve_evidence while the new side does not run it (D7). Not counted: D2 (the list runs no
# process guard; the delete stage runs it), D3 (bytes are not compared) and D8 (the delete stage only).
#
# Exit codes: 0 parity holds and the scale gate passes; 1 a mismatch, or the scale gate fails; 2 a usage, input or side
# error, with the error on stderr.
set -euo pipefail
export LC_ALL=C

KNOWN_CLASSES="tmp scripts_dirs scripts_rebuildable pkg_caches release_logs transcripts improve_evidence"
TIMEOUT_SECONDS=900
TIME_BIN=/usr/bin/time
TIME_FORMAT='%e %M'

die() { printf 'parity: %s\n' "$*" >&2; exit 2; }

usage() { printf 'usage: dev/disk-sweep/parity.sh <reference-program> | --self-test\n' >&2; exit 2; }

preflight() {
  local tool
  for tool in awk sort comm uniq find stat date grep wc timeout charliebot; do
    command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool"
  done
  [ -x "$TIME_BIN" ] || die "missing tool: $TIME_BIN"
  [ -n "${CHARLIEBOT_HOME:-}" ] || die 'CHARLIEBOT_HOME is not set'
}

# confirm_list_mode <reference>: refuses unless the script's MODE assignments are exactly the default MODE=LIST and the
# --apply arm, so running it with no argument is its list mode.
confirm_list_mode() {
  local assignments
  assignments=$(grep -n 'MODE=' -- "$1") || die "cannot confirm list mode of $1: it assigns no MODE; refusing to start"
  if [ "$(wc -l <<<"$assignments")" -ne 2 ] || ! grep -qx -- 'MODE=LIST' "$1" \
    || ! grep -qxF -- '  --apply) MODE=APPLY ;;' "$1"; then
    die "cannot confirm list mode of $1: its MODE assignments are not exactly MODE=LIST and the --apply arm" \
      "(lines: $(tr '\n' ' ' <<<"$assignments")); refusing to start"
  fi
}

# run_side <name> <label> <command...>: runs one side under the time limit and the time wrapper. Its stdout goes to
# <name>.out, its wall time and peak memory to <name>.time. A failed or timed-out side stops the run with its stderr.
run_side() {
  local name=$1 label=$2 status=0
  shift 2
  timeout "$TIMEOUT_SECONDS" "$TIME_BIN" -f "$TIME_FORMAT" -o "$WORK/$name.time" "$@" \
    > "$WORK/$name.out" 2> "$WORK/$name.err" || status=$?
  if [ "$status" -eq 124 ]; then
    die "$label timed out after $TIMEOUT_SECONDS s"
  fi
  if [ "$status" -ne 0 ]; then
    local detail
    detail=$(tail -n 3 "$WORK/$name.err" | tr '\n' ' ')
    die "$label failed (exit $status)${detail:+: $detail}"
  fi
}

# parse_reference <reference output>: writes <class> TAB <path> for each path in a class section. A section whose footer
# count differs from its paths, a missing section or a relative path is an error.
parse_reference() {
  : > "$WORK/ref.paths"
  awk -v known=" $KNOWN_CLASSES " -v paths="$WORK/ref.paths" '
    function fail(msg) { print "parity: reference output: " msg > "/dev/stderr"; failed = 1; exit 3 }
    /^== [a-z_]+: / {
      c = $2; sub(/:$/, "", c)
      if (index(known, " " c " ") == 0) fail("unknown class " c)
      if (cur != "") fail("class " cur " has no footer")
      if (c in seen) fail("class " c " has two sections")
      seen[c] = 1; cur = c; next
    }
    /^---- [a-z_]+: [0-9]+ paths, total / {
      c = $2; sub(/:$/, "", c)
      if (c != cur) fail("footer for " c " is outside its section")
      if ($3 + 0 != got[c] + 0) fail("class " c " declares " $3 " paths and lists " got[c] + 0)
      cur = ""; next
    }
    cur != "" && match($0, /^ *[0-9.]+ (B|KiB|MiB|GiB)  /) {
      p = substr($0, RLENGTH + 1)
      if (substr(p, 1, 1) != "/") fail("class " cur " lists a path that is not absolute: " p)
      got[cur]++
      print cur "\t" p > paths
    }
    END {
      if (failed) exit 3
      if (cur != "") fail("class " cur " has no footer")
      k = split(known, kc, " ")
      for (i = 1; i <= k; i++) if (!(kc[i] in seen)) fail("no section for class " kc[i])
    }' "$1"
}

# parse_new <new output>: writes the candidate rows to new.paths and the class lines to new.classes (class, count, age
# line). Any other line, an unknown class, or a class whose rows differ from its count is an error.
parse_new() {
  : > "$WORK/new.paths"
  : > "$WORK/new.classes"
  awk -F'\t' -v known=" $KNOWN_CLASSES " -v paths="$WORK/new.paths" -v classes="$WORK/new.classes" '
    function fail(msg) { print "parity: disk-sweep list output: " msg > "/dev/stderr"; failed = 1; exit 3 }
    NF == 5 && $1 == "class" {
      if (index(known, " " $2 " ") == 0) fail("unknown class " $2)
      if ($2 in declared) fail("class " $2 " is listed twice")
      declared[$2] = $3 + 0; age[$2] = $5; order[++ncls] = $2
      next
    }
    NF == 5 && $1 == "total" { next }
    NF == 5 && $4 == "candidate" {
      if (index(known, " " $1 " ") == 0) fail("unknown class " $1)
      got[$1]++
      print $1 "\t" $2 > paths
      next
    }
    { fail("unexpected line: " $0) }
    END {
      if (failed) exit 3
      for (i = 1; i <= ncls; i++) {
        c = order[i]
        if (got[c] + 0 != declared[c]) fail("class " c " declares " declared[c] " candidates and lists " got[c] + 0)
        print c "\t" declared[c] "\t" age[c] > classes
      }
    }' "$1"
}

# split_by_class <paths> <prefix>: one sorted file per known class, <prefix>.<class>, empty when the class has no paths.
split_by_class() {
  local cls
  for cls in $KNOWN_CLASSES; do : > "$WORK/$2.$cls"; done
  awk -F'\t' -v dir="$WORK" -v prefix="$2" '{ print $2 > (dir "/" prefix "." $1) }' "$1"
  for cls in $KNOWN_CLASSES; do sort -o "$WORK/$2.$cls" "$WORK/$2.$cls"; done
}

# check_unique <file> <side> <class>: a side that lists a path twice in one class is an error.
check_unique() {
  local dups
  dups=$(uniq -d "$1") || die "cannot read $1"
  if [ -n "$dups" ]; then
    die "the $2 lists a path twice in class $3: $(head -n 1 <<<"$dups")"
  fi
}

# has_class <class>: whether the new side ran the class (it printed a class line for it).
has_class() {
  awk -F'\t' -v c="$1" '$1 == c { found = 1 } END { exit !found }' "$WORK/new.classes"
}

record() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$WORK/diffs.tsv"; }

# is_drift <path>: whether the path is gone, or one of its entries has a ctime later than the comparison start.
is_drift() {
  local path=$1 newest
  if [ ! -e "$path" ] && [ ! -L "$path" ]; then
    return 0
  fi
  newest=$(find "$path" -printf '%C@\n' | sort -g | tail -n 1) || die "cannot read the ctime of $path"
  awk -v newest="$newest" -v start="$START" 'BEGIN { exit !(newest + 0 > start + 0) }'
}

# has_socket <path>: whether its tree holds a socket file, listening or not.
has_socket() {
  local found
  found=$(find "$1" -type s -print -quit) || die "cannot read $1"
  [ -n "$found" ]
}

# has_rebuild_proof <dir>: whether the directory holds a pyvenv.cfg file or a .git directory.
has_rebuild_proof() {
  if [ -f "$1/pyvenv.cfg" ] && [ ! -L "$1/pyvenv.cfg" ]; then
    return 0
  fi
  if [ -d "$1/.git" ] && [ ! -L "$1/.git" ]; then
    return 0
  fi
  return 1
}

# names_in_config <path>: whether the host config or a cron file names the path, the way the new side's reference guard
# reads them: the absolute, ~/ or real form of the path, followed by the end of the text or a character that cannot
# continue a path component. The sources are read line by line.
names_in_config() {
  local path=$1 form rc real file
  local sources=() forms=()
  if [ -f "$CHARLIEBOT_HOME/config.yaml" ]; then sources+=("$CHARLIEBOT_HOME/config.yaml"); fi
  for file in "$CHARLIEBOT_HOME/config.d/cron.d/"*.yaml; do
    if [ -f "$file" ]; then sources+=("$file"); fi
  done
  if [ "${#sources[@]}" -eq 0 ]; then return 1; fi
  real=$(readlink -f -- "$path") || die "cannot resolve $path"
  forms=("$path")
  if [ "$real" != "$path" ]; then forms+=("$real"); fi
  if [[ $path == "$HOME"/* ]]; then forms+=("~${path#"$HOME"}"); fi
  for form in "${forms[@]}"; do
    rc=0
    awk -v form="$form" '
      {
        rest = $0
        while ((at = index(rest, form)) > 0) {
          after = substr(rest, at + length(form), 1)
          if (after == "" || after !~ /[[:alnum:]_-]/) { found = 1; exit }
          rest = substr(rest, at + 1)
        }
      }
      END { exit !found }' "${sources[@]}" || rc=$?
    case $rc in
      0) return 0 ;;
      1) ;;
      *) die "cannot read the config sources for $path" ;;
    esac
  done
  return 1
}

# sidecar_age_differs <path> <age hours>: whether the entry's own mtime and its transcript unit's newest mtime fall on
# different sides of the age line. A unit is the transcript file (<stem>.jsonl or <stem>.json) with its sidecar
# directory (<stem>/ or <stem>.d/); the reference judges the file and the directory by their own mtimes.
sidecar_age_differs() {
  local path=$1 hours=$2 stem member own newest cut
  local members=()
  case $hours in
    ''|*[!0-9]*) die "no numeric age line for the transcript class: '$hours'" ;;
  esac
  case $path in
    *.jsonl) stem=${path%.jsonl} ;;
    *.json)  stem=${path%.json} ;;
    *.d)     stem=${path%.d} ;;
    *)       stem=$path ;;
  esac
  for member in "$stem.jsonl" "$stem.json" "$stem" "$stem.d"; do
    if [ -e "$member" ]; then members+=("$member"); fi
  done
  own=$(stat -c %Y -- "$path") || die "cannot read the mtime of $path"
  newest=$(find "${members[@]}" -printf '%T@\n' | sort -g | tail -n 1) || die "cannot read the unit of $path"
  cut=$(awk -v start="$START" -v hours="$hours" 'BEGIN { printf "%.3f", start - hours * 3600 }')
  awk -v own="$own" -v newest="$newest" -v cut="$cut" \
    'BEGIN { exit !((own + 0 <= cut + 0) != (newest + 0 <= cut + 0)) }'
}

# in_use_by_process <path>: whether a process this user can read holds the path, or an entry under it, as its cwd, exe
# or an open fd. Other users' entries are unreadable; the reference's own list skips them the same way.
in_use_by_process() {
  local hit
  hit=$(find /proc/[0-9]*/cwd /proc/[0-9]*/exe /proc/[0-9]*/fd/* -maxdepth 0 \
    \( -lname "$1" -o -lname "$1/*" \) -print -quit 2>"$WORK/proc.err") || true
  if grep -qvE 'Permission denied|No such file or directory' "$WORK/proc.err"; then
    die "cannot read /proc while checking $1: $(head -n 1 "$WORK/proc.err")"
  fi
  [ -n "$hit" ]
}

# classify_ref_only <class> <path>: a path the reference lists and the new side does not.
classify_ref_only() {
  local cls=$1 path=$2
  if is_drift "$path"; then
    record drift "$cls" "$path" 'changed after the comparison started (D4)'
  elif has_socket "$path"; then
    record D6 "$cls" "$path" 'its tree holds a socket file; the new side keeps it'
  elif names_in_config "$path"; then
    record D1 "$cls" "$path" 'a config source names it; the new side keeps it'
  elif [ "$cls" = scripts_rebuildable ] && ! has_rebuild_proof "$path"; then
    record D5 "$cls" "$path" 'name-matched, with neither pyvenv.cfg nor .git; the new side needs a proof'
  elif [ "$cls" = transcripts ] && sidecar_age_differs "$path" "$CLASS_HOURS"; then
    record D9 "$cls" "$path" 'its own mtime and its unit age fall on different sides of the age line'
  else
    record mismatch "$cls" "$path" 'the reference lists it; the new side does not, and no expected difference explains it'
  fi
}

# classify_new_only <class> <path>: a path the new side lists and the reference does not.
classify_new_only() {
  local cls=$1 path=$2 reason='the new side lists it; the reference does not'
  if is_drift "$path"; then
    record drift "$cls" "$path" 'changed after the comparison started (D4)'
  elif [ "$cls" = transcripts ] && sidecar_age_differs "$path" "$CLASS_HOURS"; then
    record D9 "$cls" "$path" 'its own mtime and its unit age fall on different sides of the age line'
  else
    if [ "$path" = "$REF_DIR" ] || [[ $path == "$REF_DIR"/* ]]; then
      reason+="; it is the reference's own directory, which the reference excludes"
    fi
    if in_use_by_process "$path"; then
      reason+="; a process holds it, and the list runs no process guard (the delete stage keeps it)"
    fi
    record mismatch "$cls" "$path" "$reason"
  fi
}

compare_classes() {
  local cls ref_file new_file kind reason path
  : > "$WORK/diffs.tsv"
  : > "$WORK/table.tsv"
  for cls in $KNOWN_CLASSES; do
    ref_file="$WORK/ref.$cls"
    new_file="$WORK/new.$cls"
    check_unique "$ref_file" reference "$cls"
    check_unique "$new_file" 'new side' "$cls"
    if has_class "$cls"; then
      CLASS_HOURS=$(awk -F'\t' -v c="$cls" '$1 == c { sub(/^unchanged-/, "", $3); sub(/h$/, "", $3); print $3 }' \
        "$WORK/new.classes")
      comm -23 "$ref_file" "$new_file" > "$WORK/only_ref.$cls"
      comm -13 "$ref_file" "$new_file" > "$WORK/only_new.$cls"
      while IFS= read -r path; do classify_ref_only "$cls" "$path"; done < "$WORK/only_ref.$cls"
      while IFS= read -r path; do classify_new_only "$cls" "$path"; done < "$WORK/only_new.$cls"
    else
      if [ "$cls" = improve_evidence ]; then
        kind=D7
        reason='the new side does not run this class yet, so it is not compared'
      else
        kind=mismatch
        reason='the new side does not run this class'
      fi
      while IFS= read -r path; do record "$kind" "$cls" "$path" "$reason"; done < "$ref_file"
    fi
    printf '%s\t%s\t%s\t%s\n' "$cls" "$(awk 'END { print NR }' "$ref_file")" \
      "$(awk 'END { print NR }' "$new_file")" "$(comm -12 "$ref_file" "$new_file" | awk 'END { print NR }')" \
      >> "$WORK/table.tsv"
  done
}

# kind_count <kind> <class>: the difference count of one kind in one class; an empty class counts every class.
kind_count() {
  awk -F'\t' -v k="$1" -v c="$2" '$1 == k && (c == "" || $2 == c) { n++ } END { print n + 0 }' "$WORK/diffs.tsv"
}

report() {
  local cls nref nnew nmatch
  printf 'disk-sweep parity\nreference: %s (run with no argument; its MODE assignments confirmed as list mode)\n' "$REF"
  printf 'snapshot start: %s\n\n' "$(date -u -d "@${START%.*}" '+%Y-%m-%dT%H:%M:%SZ')"
  printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %8s\n' class ref new match drift D1 D5 D6 D7 D9 mismatch
  while IFS=$'\t' read -r cls nref nnew nmatch; do
    printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %8s\n' "$cls" "$nref" "$nnew" "$nmatch" \
      "$(kind_count drift "$cls")" "$(kind_count D1 "$cls")" "$(kind_count D5 "$cls")" \
      "$(kind_count D6 "$cls")" "$(kind_count D7 "$cls")" "$(kind_count D9 "$cls")" \
      "$(kind_count mismatch "$cls")"
  done < "$WORK/table.tsv"
  printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %8s\n' total \
    "$(awk -F'\t' '{ s += $2 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(awk -F'\t' '{ s += $3 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(awk -F'\t' '{ s += $4 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(kind_count drift '')" "$(kind_count D1 '')" "$(kind_count D5 '')" "$(kind_count D6 '')" \
    "$(kind_count D7 '')" "$(kind_count D9 '')" "$(kind_count mismatch '')"
  printf '\ndifferences:\n'
  awk -F'\t' '$1 == "mismatch" { printf "  %-9s %-20s %s  -- %s\n", $1, $2, $3, $4 }' "$WORK/diffs.tsv"
  awk -F'\t' '$1 != "mismatch" { printf "  %-9s %-20s %s  -- %s\n", $1, $2, $3, $4 }' "$WORK/diffs.tsv"
  printf 'not counted: D2 (the list runs no process guard; the delete stage does), D3 (bytes are not compared),'
  printf ' D8 (the delete stage only). drift is D4.\n'
}

# report_time_and_gate: prints both sides' wall time and peak memory and the scale gate; returns 1 when the gate fails.
report_time_and_gate() {
  local ref_wall ref_peak new_wall new_peak gate
  read -r ref_wall ref_peak < "$WORK/ref.time"
  read -r new_wall new_peak < "$WORK/new.time"
  printf '\ntime and peak memory, both sides in this run:\n'
  printf '  %-18s %10s s wall %12s KiB peak RSS\n' 'reference list' "$ref_wall" "$ref_peak"
  printf '  %-18s %10s s wall %12s KiB peak RSS\n' 'disk-sweep list' "$new_wall" "$new_peak"
  if awk -v a="$new_wall" -v b="$ref_wall" 'BEGIN { exit !(a + 0 <= b + 0) }'; then
    gate=PASS
  else
    gate=FAIL
  fi
  printf 'scale gate: %s (the new list takes %s s; it must not exceed the reference'"'"'s %s s)\n' \
    "$gate" "$new_wall" "$ref_wall"
  [ "$gate" = PASS ]
}

# compare_run <reference>: the whole check. Exits 1 on a mismatch or a failed scale gate.
compare_run() {
  local ref=$1 mismatches gate
  preflight
  [ -f "$ref" ] && [ -x "$ref" ] || die "reference is not an executable file: $ref"
  REF_DIR=$(cd -- "$(dirname -- "$ref")" && pwd -P)
  REF="$REF_DIR/$(basename -- "$ref")"
  confirm_list_mode "$REF"
  WORK=$(mktemp -d) || die 'mktemp failed'
  trap 'rm -rf -- "$WORK"' EXIT
  START=$(date +%s.%N)
  run_side ref 'reference (list mode)' "$REF"
  if grep -q '^rebuildable-cleanup freed ' "$WORK/ref.out"; then
    die 'the reference printed an apply summary; it did not run in list mode'
  fi
  run_side new 'charliebot disk-sweep list' charliebot disk-sweep list
  parse_reference "$WORK/ref.out" || die 'the reference output does not parse (see above)'
  parse_new "$WORK/new.out" || die 'the disk-sweep list output does not parse (see above)'
  split_by_class "$WORK/ref.paths" ref
  split_by_class "$WORK/new.paths" new
  compare_classes
  report
  mismatches=$(kind_count mismatch '')
  if report_time_and_gate; then
    gate=PASS
  else
    gate=FAIL
  fi
  if [ "$mismatches" -eq 0 ] && [ "$gate" = PASS ]; then
    printf 'result: PASS\n'
  else
    printf 'result: FAIL (%s mismatch, scale gate %s)\n' "$mismatches" "$gate"
    exit 1
  fi
}

# ---- self-test: the tool on a synthetic tree, against stub programs ---------------------------------------------------

# build_tree <root>: the synthetic entries every case reads. All are old except the ones the cases touch; each entry is
# created before the tool runs, so its ctime is earlier than the comparison start.
build_tree() {
  local t=$1 old
  mkdir -p "$t/tmp/same" "$t/tmp/held" "$t/tmp/named_by_config" "$t/tmp/plain_old" "$t/tmp/chmod_me" \
    "$t/scripts/env_proof" "$t/scripts/node_modules" "$t/cache/uv/archive-v0/abc" \
    "$t/projects/-proj/s1/tool" "$t/projects/-proj/s2" "$t/improve/round1"
  : > "$t/scripts/env_proof/pyvenv.cfg"
  : > "$t/projects/-proj/s1.jsonl"
  : > "$t/projects/-proj/s2.jsonl"
  : > "$t/projects/-proj/s2/x.txt"
  perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Type => SOCK_STREAM, Local => $ARGV[0], Listen => 1) or die "socket: $!"' \
    "$t/tmp/held/sock"
  old=$(( $(date +%s) - 30 * 86400 ))
  find "$t" -depth -exec touch -h -d "@$old" {} +
  # A fresh file under the sidecar: the directory keeps its old mtime, the unit is recent.
  : > "$t/projects/-proj/s1/tool/fresh.txt"
}

# write_stub <path> <line...>: an executable shell stub with the given body lines.
write_stub() {
  local path=$1
  shift
  { printf '#!/usr/bin/env bash\nset -euo pipefail\n'; printf '%s\n' "$@"; } > "$path"
  chmod +x -- "$path"
}

# gen_ref <pairs> <out>: the reference's list output for the class and path pairs, in its section order.
gen_ref() {
  awk -F'\t' -v classes="$KNOWN_CLASSES" '
    { n[$1]++; item[$1, n[$1]] = $2 }
    END {
      k = split(classes, order, " ")
      for (i = 1; i <= k; i++) {
        c = order[i]
        printf "== %s: synthetic label ==\n", c
        for (j = 1; j <= n[c] + 0; j++) printf "%12s  %s\n", "1.0 KiB", item[c, j]
        printf "---- %s: %d paths, total %s\n\n", c, n[c] + 0, "1.0 KiB"
      }
      printf "== top 10 largest paths ==\n"
      printf "grand total: %s\n", "1.0 KiB"
    }' "$1" > "$2"
}

# gen_new <pairs> <classes that run> <out>: the `disk-sweep list` output for the pairs of the classes that run.
gen_new() {
  awk -F'\t' -v ran="$2" '
    BEGIN {
      age["tmp"] = "unchanged-24h"; age["scripts_dirs"] = "unchanged-72h"; age["scripts_rebuildable"] = "unchanged-24h"
      age["pkg_caches"] = "no-age-line"; age["release_logs"] = "unchanged-72h"; age["transcripts"] = "unchanged-168h"
      age["improve_evidence"] = "unchanged-168h"
    }
    { n[$1]++; item[$1, n[$1]] = $2 }
    END {
      k = split(ran, rc, " ")
      for (i = 1; i <= k; i++) {
        c = rc[i]
        printf "class\t%s\t%d\t%d\t%s\n", c, n[c] + 0, (n[c] + 0) * 1024, age[c]
        for (j = 1; j <= n[c] + 0; j++) printf "%s\t%s\t%d\tcandidate\t%s\n", c, item[c, j], 1024, age[c]
      }
      printf "total\t0\t0\t0\t0\n"
    }' "$1" > "$3"
}

# expect_run <label> <wanted exit> <needle> [tool arguments...]: runs this script with the stub PATH and the synthetic
# home, checks the exit code and the text, and prints the run's report.
expect_run() {
  local label=$1 wanted=$2 needle=$3 got=0 out
  shift 3
  out=$(PATH="$WORK/bin:$PATH" CHARLIEBOT_HOME="$WORK/home" "$SELF" "$@" 2>&1) || got=$?
  printf '%s\n' "$out" > "$WORK/last.out"
  if [ "$got" -ne "$wanted" ] || ! grep -qF -- "$needle" "$WORK/last.out"; then
    printf 'self-test FAILED: %s (exit %s, wanted %s, needle %s)\n%s\n' "$label" "$got" "$wanted" "$needle" "$out" >&2
    return 1
  fi
  printf -- '--- %s (exit %s)\n%s\nself-test ok: %s\n' "$label" "$got" "$out" "$label"
}

# expect_line <kind> <path>: the last run printed a difference of that kind for that path.
expect_line() {
  awk -v k="$1" -v p="$2" '$1 == k && index($0, p) { found = 1 } END { exit !found }' "$WORK/last.out"
}

self_test() {
  local t status=0 common explained drift plain
  SELF=$(cd -- "$(dirname -- "$0")" && pwd -P)/$(basename -- "$0")
  WORK=$(mktemp -d) || die 'mktemp failed'
  trap 'rm -rf -- "$WORK"' EXIT
  t="$WORK/tree"
  mkdir -p "$WORK/home" "$WORK/bin" "$WORK/fx"
  build_tree "$t"
  # The second line names a path that only starts with the injected entry's path: it must not count as naming it.
  printf 'disk_sweep_fixture: %s\nprefix_trap: %s-copy\n' "$t/tmp/named_by_config" "$t/tmp/plain_old" \
    > "$WORK/home/config.yaml"
  export CHARLIEBOT_HOME="$WORK/home"

  common="$WORK/common.pairs"
  explained="$WORK/explained.pairs"
  drift="$WORK/drift.pairs"
  plain="$WORK/plain.pairs"
  printf 'tmp\t%s\nscripts_rebuildable\t%s\npkg_caches\t%s\ntranscripts\t%s\ntranscripts\t%s\n' \
    "$t/tmp/same" "$t/scripts/env_proof" "$t/cache/uv/archive-v0/abc" "$t/projects/-proj/s2.jsonl" \
    "$t/projects/-proj/s2" > "$common"
  printf 'tmp\t%s\ntmp\t%s\nscripts_rebuildable\t%s\ntranscripts\t%s\ntranscripts\t%s\nimprove_evidence\t%s\n' \
    "$t/tmp/held" "$t/tmp/named_by_config" "$t/scripts/node_modules" "$t/projects/-proj/s1.jsonl" \
    "$t/projects/-proj/s1" "$t/improve/round1" > "$explained"
  printf 'tmp\t%s\n' "$t/tmp/chmod_me" > "$drift"
  printf 'tmp\t%s\n' "$t/tmp/plain_old" > "$plain"
  local ran='tmp scripts_dirs scripts_rebuildable pkg_caches release_logs transcripts'

  # Case: the same paths on both sides.
  gen_ref "$common" "$WORK/match.ref.out"
  gen_new "$common" "$ran" "$WORK/match.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/match.new.out'"
  write_stub "$WORK/match.ref" 'MODE=LIST' 'case "${1:-}" in' '  "") ;;' '  --apply) MODE=APPLY ;;' '  *) exit 2 ;;' 'esac' \
    "cat -- '$WORK/match.ref.out'"
  expect_run 'match: the same paths on both sides' 0 'result: PASS' "$WORK/match.ref" || status=1

  # Case: expected differences only, plus a drift on the new side. Each kind is named on its line.
  cat "$common" "$explained" > "$WORK/explained.ref.pairs"
  cat "$common" "$drift" > "$WORK/explained.new.pairs"
  gen_ref "$WORK/explained.ref.pairs" "$WORK/explained.ref.out"
  gen_new "$WORK/explained.new.pairs" "$ran" "$WORK/explained.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' \
    "chmod 700 -- '$t/tmp/chmod_me'" "cat -- '$WORK/explained.new.out'"
  write_stub "$WORK/explained.ref" 'MODE=LIST' 'case "${1:-}" in' '  "") ;;' '  --apply) MODE=APPLY ;;' '  *) exit 2 ;;' 'esac' \
    "cat -- '$WORK/explained.ref.out'"
  if expect_run 'explained: D1 D5 D6 D7 D9 and drift, no mismatch' 0 'result: PASS' "$WORK/explained.ref"; then
    expect_line D6 "$t/tmp/held" || { printf 'self-test FAILED: D6 line for the socket entry\n' >&2; status=1; }
    expect_line D1 "$t/tmp/named_by_config" || { printf 'self-test FAILED: D1 line for the config-named entry\n' >&2; status=1; }
    expect_line D5 "$t/scripts/node_modules" || { printf 'self-test FAILED: D5 line for the name-matched entry\n' >&2; status=1; }
    expect_line D9 "$t/projects/-proj/s1.jsonl" || { printf 'self-test FAILED: D9 line for the transcript file\n' >&2; status=1; }
    expect_line D9 "$t/projects/-proj/s1" || { printf 'self-test FAILED: D9 line for the sidecar directory\n' >&2; status=1; }
    expect_line D7 "$t/improve/round1" || { printf 'self-test FAILED: D7 line for class 7\n' >&2; status=1; }
    expect_line drift "$t/tmp/chmod_me" || { printf 'self-test FAILED: drift line for the changed entry\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: the same, with one injected mismatch on the reference side only. The tool must exit 1 and name it.
  cat "$common" "$explained" "$plain" > "$WORK/injected.ref.pairs"
  gen_ref "$WORK/injected.ref.pairs" "$WORK/injected.ref.out"
  write_stub "$WORK/injected.ref" 'MODE=LIST' 'case "${1:-}" in' '  "") ;;' '  --apply) MODE=APPLY ;;' '  *) exit 2 ;;' 'esac' \
    "cat -- '$WORK/injected.ref.out'"
  if expect_run 'injected: one unexplained mismatch fails the run' 1 'result: FAIL' "$WORK/injected.ref"; then
    expect_line mismatch "$t/tmp/plain_old" || { printf 'self-test FAILED: mismatch line for the injected entry\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: the same paths, and the new side sleeps past the reference. The scale gate fails and the run exits 1.
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' 'sleep 1' "cat -- '$WORK/match.new.out'"
  expect_run 'scale gate: the new list slower than the reference fails' 1 'scale gate: FAIL' "$WORK/match.ref" || status=1

  # Case: the reference assigns MODE=APPLY by default. The tool refuses before it runs the script.
  write_stub "$WORK/apply.ref" 'MODE=APPLY' "touch -- '$WORK/apply.ran'" 'case "${1:-}" in' '  "") ;;' \
    '  --apply) MODE=APPLY ;;' '  *) exit 2 ;;' 'esac' "cat -- '$WORK/match.ref.out'"
  expect_run 'refuse: the reference is not provably in list mode' 2 'cannot confirm list mode' "$WORK/apply.ref" || status=1
  if [ -e "$WORK/apply.ran" ]; then
    printf 'self-test FAILED: the refused reference ran\n' >&2
    status=1
  fi

  # Case: no argument, and a reference path that is not an executable file.
  expect_run 'usage: no argument' 2 'usage:' || status=1
  expect_run 'input: the reference path is missing' 2 'not an executable file' "$WORK/no-such-reference" || status=1

  # Case: the new side fails. The run stops with its error and no comparison.
  write_stub "$WORK/bin/charliebot" 'exit 3'
  expect_run 'side failure: the new list exits non-zero' 2 'charliebot disk-sweep list failed (exit 3)' "$WORK/match.ref" \
    || status=1

  if [ "$status" -eq 0 ]; then
    printf 'self-test: all cases ok\n'
  else
    printf 'self-test: FAILED\n' >&2
    exit 1
  fi
}

main() {
  case "${1:-}" in
    --self-test)
      [ "$#" -eq 1 ] || die '--self-test takes no argument'
      self_test
      ;;
    '')
      usage
      ;;
    *)
      [ "$#" -eq 1 ] || usage
      compare_run "$1"
      ;;
  esac
}

main "$@"
