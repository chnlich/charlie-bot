#!/usr/bin/env bash
# The disk-sweep parity check: the old cleanup program's list mode against `charliebot disk-sweep list`, on one
# snapshot, class by class. The new side's list-only wall time must stay within SCALE_GATE_SECONDS.
#
#   dev/disk-sweep/parity.sh <reference-program>
#   dev/disk-sweep/parity.sh --self-test
#
# The reference runs once with no argument, which is its list mode. Before it runs, the tool confirms that the script's
# MODE assignments are exactly the default `MODE=LIST` and the `--apply` arm, and it refuses to start otherwise. Then
# `charliebot disk-sweep list` runs once from PATH. The tool deletes nothing: it never passes --apply, and it writes
# only its own scratch directory. Nothing on the daily handler's path calls it.
#
# After its candidate rows, the new side prints one `in-use` row per selected path that a live process holds, and one
# `kept` row per path a guard keeps: the guard (`resume` or `reference`) and the record file that names the path. The
# tool counts an in-use row as a selected path. It takes the kept rows as the proof of a keep and reads no trigger,
# session or config record itself.
#
# A path that one side lists and the other does not is sorted as one of:
#   drift      one of its entries has a ctime later than the comparison start (D4). Not compared.
#   excluded   it lies under the reference program's own directory. Not compared; the report counts it.
#   reference-only (the reference selects, the new side keeps):
#     D1       the new side's kept row names the path as kept by a pending trigger, the host config, a cron
#              file, a systemd unit or a crontab.
#     D10      the new side's kept row names the session or run record that resumes the transcript.
#     D5       a name-matched rebuildable entry with neither pyvenv.cfg nor .git: the narrowed class 3.
#     D6       its tree holds a socket file, which the new side's socket guard keeps.
#     D9       a transcript whose own mtime and its unit's newest mtime fall on different sides of the age line.
#     mismatch anything else, a keep with no kept row included. Exits 1.
#   new-only (the new side selects, the reference does not):
#     D11      a live process holds the path as its cwd, its exe or an fd; the tool names the pid and the kind. Or the
#              new side reports the path in use, and no link that this check reads names its holder.
#     mismatch anything else, a path with no live holder and no in-use row included. Exits 1.
# Not compared: class improve_evidence while the new side does not run it (D7). Not counted: D3 (bytes are not
# compared) and D8 (the delete stage only). D2 is retired: a path the list reports in use is a selected path, and D11
# explains it.
# The delete-stage holder check is covered by rust/crates/features/disk_sweep/src/standing/tests.rs::
# test_a_path_a_process_opens_after_the_scan_is_kept.
#
# Exit codes: 0 parity holds and the scale gate passes; 1 a mismatch, or the scale gate fails; 2 a usage, input or side
# error, with the error on stderr.
set -euo pipefail
export LC_ALL=C

KNOWN_CLASSES="tmp scripts_dirs scripts_rebuildable pkg_caches release_logs transcripts improve_evidence"
TIMEOUT_SECONDS=900
# The new side's list-only wall time limit: half the run deadline (300 s), so the deletes keep the other half.
SCALE_GATE_SECONDS=150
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

# parse_new <new output>: writes the candidate and in-use rows to new.paths, the in-use rows also to new.inuse, the
# class lines to new.classes (class, count, age line) and the kept rows to new.kept (class, path, guard, record). Any
# other line, an unknown class or guard, or a class whose candidate rows differ from its count is an error.
parse_new() {
  : > "$WORK/new.paths"
  : > "$WORK/new.inuse"
  : > "$WORK/new.classes"
  : > "$WORK/new.kept"
  awk -F'\t' -v known=" $KNOWN_CLASSES " -v paths="$WORK/new.paths" -v inuse="$WORK/new.inuse" \
    -v classes="$WORK/new.classes" -v kept="$WORK/new.kept" '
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
    NF == 5 && $4 == "kept" {
      if (index(known, " " $1 " ") == 0) fail("unknown class " $1)
      if ($3 != "resume" && $3 != "reference") fail("unknown guard " $3 " for " $2)
      print $1 "\t" $2 "\t" $3 "\t" $5 > kept
      next
    }
    NF == 5 && $4 == "in-use" {
      if (index(known, " " $1 " ") == 0) fail("unknown class " $1)
      print $1 "\t" $2 > paths
      print $1 "\t" $2 > inuse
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

# drop_reference_dir <file> <side> <class>: removes from the sorted list <file> each path under the reference program's
# own directory, on both sides alike, and records how many it removed in excluded.tsv.
drop_reference_dir() {
  local dropped
  : > "$1.kept"
  dropped=$(REF_DIR="$REF_DIR" awk -v out="$1.kept" '
    BEGIN { dir = ENVIRON["REF_DIR"] }
    $0 == dir || index($0, dir "/") == 1 { n++; next }
    { print > out }
    END { print n + 0 }' "$1") || die "cannot read $1"
  mv -- "$1.kept" "$1"
  printf '%s\t%s\t%s\n' "$2" "$3" "$dropped" >> "$WORK/excluded.tsv"
}

# kept_lookup <class> <path>: sets KEPT_GUARD and KEPT_RECORD from the new side's kept row for the path, and returns 1
# when the new side reports no keep with a record file for it. A read failure stops the run.
kept_lookup() {
  local out rc=0
  out=$(P="$2" C="$1" awk -F'\t' '
    $1 == ENVIRON["C"] && $2 == ENVIRON["P"] && $4 != "" { print $3 "\t" $4; found = 1; exit }
    END { exit !found }' "$WORK/new.kept") || rc=$?
  case $rc in
    0) KEPT_GUARD=${out%%$'\t'*}; KEPT_RECORD=${out#*$'\t'}; return 0 ;;
    1) return 1 ;;
    *) die "cannot read the kept rows in $WORK/new.kept" ;;
  esac
}

# in_use_lookup <class> <path>: returns 0 when the new side reports the path in use, and 1 when it does not. A read
# failure stops the run.
in_use_lookup() {
  local rc=0
  C="$1" P="$2" awk -F'\t' '
    $1 == ENVIRON["C"] && $2 == ENVIRON["P"] { found = 1; exit }
    END { exit !found }' "$WORK/new.inuse" || rc=$?
  case $rc in
    0) return 0 ;;
    1) return 1 ;;
    *) die "cannot read the in-use rows in $WORK/new.inuse" ;;
  esac
}

# holder_of <path>: sets HOLDER to the pid and the way the first live process holds the path, or an entry under it:
# `pid N as its cwd`, `pid N as its exe` or `pid N as its fd K`. Returns 1 when no process holds it. Other users'
# processes are unreadable, the same limit as the reference's own list; any other read failure stops the run.
holder_of() {
  local hit rest pid how
  case $1 in
    *[*?[]*) die "cannot check the holders of $1: its path has glob characters" ;;
  esac
  hit=$(find /proc/[0-9]*/cwd /proc/[0-9]*/exe /proc/[0-9]*/fd/* -maxdepth 0 \
    \( -lname "$1" -o -lname "$1/*" \) -print -quit 2>"$WORK/proc.err") || true
  if grep -qvE 'Permission denied|No such file or directory' "$WORK/proc.err"; then
    die "cannot read /proc while checking $1: $(head -n 1 "$WORK/proc.err")"
  fi
  [ -n "$hit" ] || return 1
  rest=${hit#/proc/}
  pid=${rest%%/*}
  rest=${rest#*/}
  case $rest in
    cwd) how=cwd ;;
    exe) how=exe ;;
    fd/*) how="fd ${rest#fd/}" ;;
    *) die "unexpected holder link $hit" ;;
  esac
  HOLDER="pid $pid as its $how"
}

# classify_ref_only <class> <path>: a path the reference lists and the new side does not.
classify_ref_only() {
  local cls=$1 path=$2
  if is_drift "$path"; then
    record drift "$cls" "$path" 'changed after the comparison started (D4)'
  elif kept_lookup "$cls" "$path"; then
    if [ "$KEPT_GUARD" = reference ]; then
      record D1 "$cls" "$path" \
        "the new side keeps it: a pending trigger, host config, cron file, unit or crontab names it: $KEPT_RECORD"
    else
      record D10 "$cls" "$path" "the new side keeps it: the resume record $KEPT_RECORD names its session"
    fi
  elif has_socket "$path"; then
    record D6 "$cls" "$path" 'its tree holds a socket file; the new side keeps it'
  elif [ "$cls" = scripts_rebuildable ] && ! has_rebuild_proof "$path"; then
    record D5 "$cls" "$path" 'name-matched, with neither pyvenv.cfg nor .git; the new side needs a proof'
  elif [ "$cls" = transcripts ] && sidecar_age_differs "$path" "$CLASS_HOURS"; then
    record D9 "$cls" "$path" 'its own mtime and its unit age fall on different sides of the age line'
  else
    record mismatch "$cls" "$path" 'the reference lists it; the new side does not, and it reports no keep for it'
  fi
}

# classify_new_only <class> <path>: a path the new side lists and the reference does not.
classify_new_only() {
  local cls=$1 path=$2
  if is_drift "$path"; then
    record drift "$cls" "$path" 'changed after the comparison started (D4)'
  elif holder_of "$path"; then
    record D11 "$cls" "$path" "a live process holds it: $HOLDER"
  elif in_use_lookup "$cls" "$path"; then
    record D11 "$cls" "$path" 'the new side reports it in use, and no link that this check reads names its holder'
  else
    record mismatch "$cls" "$path" 'the new side selects it, the reference does not, and no live process holds it'
  fi
}

compare_classes() {
  local cls ref_file new_file path
  : > "$WORK/diffs.tsv"
  : > "$WORK/table.tsv"
  : > "$WORK/excluded.tsv"
  for cls in $KNOWN_CLASSES; do
    ref_file="$WORK/ref.$cls"
    new_file="$WORK/new.$cls"
    check_unique "$ref_file" reference "$cls"
    check_unique "$new_file" 'new side' "$cls"
    drop_reference_dir "$ref_file" reference "$cls"
    drop_reference_dir "$new_file" new "$cls"
    if has_class "$cls"; then
      CLASS_HOURS=$(awk -F'\t' -v c="$cls" '$1 == c { sub(/^unchanged-/, "", $3); sub(/h$/, "", $3); print $3 }' \
        "$WORK/new.classes")
      comm -23 "$ref_file" "$new_file" > "$WORK/only_ref.$cls"
      comm -13 "$ref_file" "$new_file" > "$WORK/only_new.$cls"
      while IFS= read -r path; do classify_ref_only "$cls" "$path"; done < "$WORK/only_ref.$cls"
      while IFS= read -r path; do classify_new_only "$cls" "$path"; done < "$WORK/only_new.$cls"
    else
      # The reference lists the class but the new side does not run it: class 7 is the planned case; any other class
      # is a mismatch.
      if [ "$cls" = improve_evidence ]; then
        while IFS= read -r path; do
          record D7 "$cls" "$path" 'the new side does not run this class yet, so it is not compared'
        done < "$ref_file"
      else
        while IFS= read -r path; do
          record mismatch "$cls" "$path" 'the new side does not run this class'
        done < "$ref_file"
      fi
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
  local cls nref nnew nmatch excluded
  excluded=$(awk -F'\t' '{ s += $3 } END { print s + 0 }' "$WORK/excluded.tsv")
  printf 'disk-sweep parity\nreference: %s (run with no argument; its MODE assignments confirmed as list mode)\n' "$REF"
  printf 'snapshot start: %s\n' "$(date -u -d "@${START%.*}" '+%Y-%m-%dT%H:%M:%SZ')"
  printf 'excluded (under the reference directory %s, both sides): %s\n\n' "$REF_DIR" "$excluded"
  printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %4s %4s %8s\n' \
    class ref new match drift D1 D5 D6 D7 D9 D10 D11 mismatch
  while IFS=$'\t' read -r cls nref nnew nmatch; do
    printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %4s %4s %8s\n' "$cls" "$nref" "$nnew" "$nmatch" \
      "$(kind_count drift "$cls")" "$(kind_count D1 "$cls")" "$(kind_count D5 "$cls")" \
      "$(kind_count D6 "$cls")" "$(kind_count D7 "$cls")" "$(kind_count D9 "$cls")" \
      "$(kind_count D10 "$cls")" "$(kind_count D11 "$cls")" "$(kind_count mismatch "$cls")"
  done < "$WORK/table.tsv"
  printf '%-20s %5s %5s %6s %6s %4s %4s %4s %4s %4s %4s %4s %8s\n' total \
    "$(awk -F'\t' '{ s += $2 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(awk -F'\t' '{ s += $3 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(awk -F'\t' '{ s += $4 } END { print s + 0 }' "$WORK/table.tsv")" \
    "$(kind_count drift '')" "$(kind_count D1 '')" "$(kind_count D5 '')" "$(kind_count D6 '')" \
    "$(kind_count D7 '')" "$(kind_count D9 '')" "$(kind_count D10 '')" "$(kind_count D11 '')" \
    "$(kind_count mismatch '')"
  printf '\ndifferences:\n'
  awk -F'\t' '$1 == "mismatch" { printf "  %-9s %-20s %s  -- %s\n", $1, $2, $3, $4 }' "$WORK/diffs.tsv"
  awk -F'\t' '$1 != "mismatch" { printf "  %-9s %-20s %s  -- %s\n", $1, $2, $3, $4 }' "$WORK/diffs.tsv"
  printf 'not counted: D3 (bytes are not compared), D8 (the delete stage only). drift is D4. D2 is retired.\n'
}

# scale_gate_passes <seconds>: whether the new side's list-only wall time is within SCALE_GATE_SECONDS.
scale_gate_passes() {
  awk -v wall="$1" -v limit="$SCALE_GATE_SECONDS" 'BEGIN { exit !(wall + 0 <= limit + 0) }'
}

# report_time_and_gate: prints both sides' wall time and peak memory, then the scale gate. The reference's time is for
# information; the gate reads only the new side. Returns 1 when the gate fails.
report_time_and_gate() {
  local ref_wall ref_peak new_wall new_peak gate
  read -r ref_wall ref_peak < "$WORK/ref.time"
  read -r new_wall new_peak < "$WORK/new.time"
  printf '\ntime and peak memory, both sides in this run:\n'
  printf '  %-18s %10s s wall %12s KiB peak RSS (information only)\n' 'reference list' "$ref_wall" "$ref_peak"
  printf '  %-18s %10s s wall %12s KiB peak RSS\n' 'disk-sweep list' "$new_wall" "$new_peak"
  if scale_gate_passes "$new_wall"; then
    gate=PASS
  else
    gate=FAIL
  fi
  printf 'scale gate: %s (the new list takes %s s; the limit is %s s)\n' "$gate" "$new_wall" "$SCALE_GATE_SECONDS"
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

# ---- self-test: the tool on a synthetic tree, against stub programs and real holder processes ---------------------------

# build_tree <root>: the synthetic entries every case reads. All are old except the ones the cases touch; each entry is
# created before the tool runs, so its ctime is earlier than the comparison start.
build_tree() {
  local t=$1 old
  mkdir -p "$t/tmp/same" "$t/tmp/held" "$t/tmp/kept_by_trigger" "$t/tmp/plain_old" "$t/tmp/chmod_me" \
    "$t/tmp/held_cwd" "$t/tmp/held_fd" "$t/tmp/held_exe" \
    "$t/scripts/env_proof" "$t/scripts/node_modules" "$t/cache/uv/archive-v0/abc" \
    "$t/projects/-proj/s1/tool" "$t/projects/-proj/s2" "$t/projects/-proj/s3" "$t/projects/-proj/s4" \
    "$t/projects/-proj/s5" "$t/improve/round1"
  : > "$t/scripts/env_proof/pyvenv.cfg"
  : > "$t/projects/-proj/s1.jsonl"
  : > "$t/projects/-proj/s2.jsonl"
  : > "$t/projects/-proj/s2/x.txt"
  : > "$t/projects/-proj/s3.jsonl"
  : > "$t/projects/-proj/s3/x.txt"
  : > "$t/projects/-proj/s4.jsonl"
  : > "$t/projects/-proj/s4/x.txt"
  : > "$t/projects/-proj/s5.jsonl"
  : > "$t/projects/-proj/s5/x.txt"
  : > "$t/tmp/held_fd/file"
  perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Type => SOCK_STREAM, Local => $ARGV[0], Listen => 1) or die "socket: $!"' \
    "$t/tmp/held/sock"
  old=$(( $(date +%s) - 30 * 86400 ))
  find "$t" -depth -exec touch -h -d "@$old" {} +
  # A fresh file under the sidecar: the directory keeps its old mtime, the unit is recent.
  : > "$t/projects/-proj/s1/tool/fresh.txt"
}

# start_holders <tree>: starts three live processes that hold entries of the tree: one with its cwd in tmp/held_cwd, one
# with fd 3 open on tmp/held_fd/file, and one run from a copy of sleep in tmp/held_exe. Their pids go to HOLDER_CWD,
# HOLDER_FD and HOLDER_EXE. The processes exit when stop_holders kills them.
start_holders() {
  local t=$1
  cp -L -- "$(command -v sleep)" "$t/tmp/held_exe/sleep"
  ( cd -- "$t/tmp/held_cwd" && exec sleep 300 ) &
  HOLDER_CWD=$!
  sleep 300 3< "$t/tmp/held_fd/file" &
  HOLDER_FD=$!
  "$t/tmp/held_exe/sleep" 300 &
  HOLDER_EXE=$!
  wait_for_link "$HOLDER_CWD" cwd "$t/tmp/held_cwd"
  wait_for_link "$HOLDER_FD" fd/3 "$t/tmp/held_fd/file"
  wait_for_link "$HOLDER_EXE" exe "$t/tmp/held_exe/sleep"
}

# wait_for_link <pid> <link> <target>: waits, for up to 10 s, until /proc/<pid>/<link> names <target>. A forked child
# sets its cwd, fd and exe after the fork, so the tool must not look before then.
wait_for_link() {
  local tries=0
  until [ "$(readlink "/proc/$1/$2" 2>/dev/null || true)" = "$3" ]; do
    tries=$((tries + 1))
    [ "$tries" -lt 100 ] || die "process $1 never showed $2 as $3"
    sleep 0.1
  done
}

# stop_holders: kills and reaps the holder processes that start_holders started.
stop_holders() {
  local pid
  for pid in ${HOLDER_CWD:-} ${HOLDER_FD:-} ${HOLDER_EXE:-}; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  HOLDER_CWD= HOLDER_FD= HOLDER_EXE=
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

# gen_new <pairs> <classes that run> <kept rows> <out>: the `disk-sweep list` output for the pairs of the classes that run,
# then one kept row per <kept rows> line (class, path, guard, record).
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
    }' "$1" > "$4"
  awk -F'\t' '{ printf "%s\t%s\t%s\tkept\t%s\n", $1, $2, $3, $4 }' "$3" >> "$4"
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

# expect_text <text>: the last run printed the text.
expect_text() {
  grep -qF -- "$1" "$WORK/last.out"
}

self_test() {
  local t status=0 common explained drift kept plain held s5 owned nokept recordless ran
  SELF=$(cd -- "$(dirname -- "$0")" && pwd -P)/$(basename -- "$0")
  WORK=$(cd -- "$(mktemp -d)" && pwd -P) || die 'mktemp failed'
  HOLDER_CWD= HOLDER_FD= HOLDER_EXE=
  trap 'stop_holders; rm -rf -- "$WORK"' EXIT
  t="$WORK/tree"
  # The reference program lives in its own directory, so the paths under the tree are not under it.
  mkdir -p "$WORK/home" "$WORK/bin" "$WORK/refdir"
  build_tree "$t"
  export CHARLIEBOT_HOME="$WORK/home"

  common="$WORK/common.pairs"
  explained="$WORK/explained.pairs"
  nokept="$WORK/nokept.pairs"
  kept="$WORK/kept.rows"
  drift="$WORK/drift.pairs"
  plain="$WORK/plain.pairs"
  held="$WORK/held.pairs"
  s5="$WORK/s5.pairs"
  owned="$WORK/owned.pairs"
  printf 'tmp\t%s\nscripts_rebuildable\t%s\npkg_caches\t%s\ntranscripts\t%s\ntranscripts\t%s\n' \
    "$t/tmp/same" "$t/scripts/env_proof" "$t/cache/uv/archive-v0/abc" "$t/projects/-proj/s2.jsonl" \
    "$t/projects/-proj/s2" > "$common"
  # Reference-only paths the new side keeps for a reason it reports (D1, D10), and the proofs of D5, D6, D7 and D9.
  printf 'tmp\t%s\ntmp\t%s\nscripts_rebuildable\t%s\ntranscripts\t%s\ntranscripts\t%s\ntranscripts\t%s\ntranscripts\t%s\nimprove_evidence\t%s\n' \
    "$t/tmp/held" "$t/tmp/kept_by_trigger" "$t/scripts/node_modules" "$t/projects/-proj/s1.jsonl" \
    "$t/projects/-proj/s1" "$t/projects/-proj/s3.jsonl" "$t/projects/-proj/s3" "$t/improve/round1" > "$explained"
  # Reference-only transcripts with no kept row: the new side reports no record for them (D10 without its record).
  printf 'transcripts\t%s\ntranscripts\t%s\n' "$t/projects/-proj/s4.jsonl" "$t/projects/-proj/s4" > "$nokept"
  printf 'transcripts\t%s\tresume\t\ntranscripts\t%s\tresume\t\n' \
    "$t/projects/-proj/s4.jsonl" "$t/projects/-proj/s4" > "$WORK/recordless.rows"
  recordless="$WORK/recordless.rows"
  printf 'tmp\t%s\treference\t%s\ntranscripts\t%s\tresume\t%s\ntranscripts\t%s\tresume\t%s\n' \
    "$t/tmp/kept_by_trigger" "$WORK/home/triggers/pending.json" \
    "$t/projects/-proj/s3.jsonl" "$WORK/home/sessions/s3/metadata.json" \
    "$t/projects/-proj/s3" "$WORK/home/sessions/s3/metadata.json" > "$kept"
  printf 'tmp\t%s\n' "$t/tmp/chmod_me" > "$drift"
  printf 'tmp\t%s\n' "$t/tmp/plain_old" > "$plain"
  # New-side-only paths that live processes hold: the cwd, fd and exe holders started by start_holders.
  printf 'tmp\t%s\ntmp\t%s\ntmp\t%s\n' "$t/tmp/held_cwd" "$t/tmp/held_fd" "$t/tmp/held_exe" > "$held"
  # A new-side-only transcript that no process holds.
  printf 'transcripts\t%s\n' "$t/projects/-proj/s5.jsonl" > "$s5"
  # A new-side-only path under the reference program's own directory: excluded, not a difference.
  printf 'tmp\t%s\n' "$WORK/refdir/owned" > "$owned"
  ran='tmp scripts_dirs scripts_rebuildable pkg_caches release_logs transcripts'
  : > "$WORK/no-kept.rows"

  local ref_stub='MODE=LIST'
  local ref_body=('case "${1:-}" in' '  "") ;;' '  --apply) MODE=APPLY ;;' '  *) exit 2 ;;' 'esac')

  # Case: the same paths on both sides.
  gen_ref "$common" "$WORK/match.ref.out"
  gen_new "$common" "$ran" "$WORK/no-kept.rows" "$WORK/match.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/match.new.out'"
  write_stub "$WORK/refdir/match.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/match.ref.out'"
  expect_run 'match: the same paths on both sides' 0 'result: PASS' "$WORK/refdir/match.ref" || status=1

  # Case: expected differences on both sides, a drift on the new side, and the keeps the new side reports. Each kind is
  # named on its line. The stub changes the drift path's mode after the reference runs.
  cat "$common" "$explained" > "$WORK/explained.ref.pairs"
  cat "$common" "$drift" > "$WORK/explained.new.pairs"
  gen_ref "$WORK/explained.ref.pairs" "$WORK/explained.ref.out"
  gen_new "$WORK/explained.new.pairs" "$ran" "$kept" "$WORK/explained.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' \
    "chmod 700 -- '$t/tmp/chmod_me'" "cat -- '$WORK/explained.new.out'"
  write_stub "$WORK/refdir/explained.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/explained.ref.out'"
  if expect_run 'explained: D1, D5, D6, D7, D9, D10 with their records, and drift, no mismatch' 0 'result: PASS' \
    "$WORK/refdir/explained.ref"; then
    expect_line D1 "$t/tmp/kept_by_trigger" && expect_text "$WORK/home/triggers/pending.json" \
      || { printf 'self-test FAILED: D1 line naming the trigger file\n' >&2; status=1; }
    expect_line D10 "$t/projects/-proj/s3.jsonl" && expect_text "$WORK/home/sessions/s3/metadata.json" \
      || { printf 'self-test FAILED: D10 line naming the resume record\n' >&2; status=1; }
    expect_line D6 "$t/tmp/held" || { printf 'self-test FAILED: D6 line for the socket entry\n' >&2; status=1; }
    expect_line D5 "$t/scripts/node_modules" || { printf 'self-test FAILED: D5 line for the name-matched entry\n' >&2; status=1; }
    expect_line D9 "$t/projects/-proj/s1.jsonl" || { printf 'self-test FAILED: D9 line for the transcript file\n' >&2; status=1; }
    expect_line D9 "$t/projects/-proj/s1" || { printf 'self-test FAILED: D9 line for the sidecar directory\n' >&2; status=1; }
    expect_line D7 "$t/improve/round1" || { printf 'self-test FAILED: D7 line for class 7\n' >&2; status=1; }
    expect_line drift "$t/tmp/chmod_me" || { printf 'self-test FAILED: drift line for the changed entry\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: the same, with a reference-only transcript that the new side reports no keep for. It must fail: D10 needs its
  # resume record.
  cat "$common" "$explained" "$nokept" > "$WORK/nokept.ref.pairs"
  gen_ref "$WORK/nokept.ref.pairs" "$WORK/nokept.ref.out"
  write_stub "$WORK/refdir/nokept.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/nokept.ref.out'"
  if expect_run 'D10 without its record: a keep with no reported record fails the run' 1 'result: FAIL' \
    "$WORK/refdir/nokept.ref"; then
    expect_line mismatch "$t/projects/-proj/s4.jsonl" \
      || { printf 'self-test FAILED: mismatch line for the unrecorded transcript\n' >&2; status=1; }
  else
    status=1
  fi

  # A row that names the resume guard but leaves its record field empty is no proof of a resume keep.
  gen_new "$WORK/explained.new.pairs" "$ran" "$recordless" "$WORK/recordless.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/recordless.new.out'"
  if expect_run 'D10 with an empty record field: the keep fails' 1 'result: FAIL' "$WORK/refdir/nokept.ref"; then
    expect_line mismatch "$t/projects/-proj/s4.jsonl" \
      || { printf 'self-test FAILED: mismatch line for the empty resume record\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: one injected mismatch on the reference side only. The tool must exit 1 and name it.
  cat "$common" "$explained" "$plain" > "$WORK/injected.ref.pairs"
  gen_ref "$WORK/injected.ref.pairs" "$WORK/injected.ref.out"
  write_stub "$WORK/refdir/injected.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/injected.ref.out'"
  if expect_run 'injected: one unexplained mismatch fails the run' 1 'result: FAIL' "$WORK/refdir/injected.ref"; then
    expect_line mismatch "$t/tmp/plain_old" || { printf 'self-test FAILED: mismatch line for the injected entry\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: D11. The three holders are alive, so each new-side-only path has a live holder: the tool names its pid and how
  # it holds it.
  start_holders "$t"
  gen_ref "$common" "$WORK/held.ref.out"
  cat "$common" "$held" > "$WORK/held.new.pairs"
  gen_new "$WORK/held.new.pairs" "$ran" "$WORK/no-kept.rows" "$WORK/held.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/held.new.out'"
  write_stub "$WORK/refdir/held.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/held.ref.out'"
  if expect_run 'D11: a select-side path with a live holder passes' 0 'result: PASS' "$WORK/refdir/held.ref"; then
    expect_text "pid $HOLDER_CWD as its cwd" || { printf 'self-test FAILED: D11 line names the cwd holder\n' >&2; status=1; }
    expect_text "pid $HOLDER_FD as its fd 3" || { printf 'self-test FAILED: D11 line names the fd holder\n' >&2; status=1; }
    expect_text "pid $HOLDER_EXE as its exe" || { printf 'self-test FAILED: D11 line names the exe holder\n' >&2; status=1; }
    expect_line D11 "$t/tmp/held_cwd" || { printf 'self-test FAILED: D11 line for the cwd path\n' >&2; status=1; }
  else
    status=1
  fi
  stop_holders

  # Case: the same paths once their holders are gone. Without a live holder each one fails the run.
  if expect_run 'D11 without a live holder: the same select-side paths fail the run' 1 'result: FAIL' \
    "$WORK/refdir/held.ref"; then
    expect_line mismatch "$t/tmp/held_cwd" || { printf 'self-test FAILED: mismatch line for the unheld cwd path\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: a select-side transcript outside D11: no live process holds it, so the run fails.
  cat "$common" "$s5" > "$WORK/s5.new.pairs"
  gen_new "$WORK/s5.new.pairs" "$ran" "$WORK/no-kept.rows" "$WORK/s5.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/s5.new.out'"
  if expect_run 'a select-side transcript outside D11 fails the run' 1 'result: FAIL' "$WORK/refdir/match.ref"; then
    expect_line mismatch "$t/projects/-proj/s5.jsonl" \
      || { printf 'self-test FAILED: mismatch line for the select-side transcript\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: an in-use row is a selected path. The reference lists the same path too, so the two sides match.
  printf 'tmp\t%s\t1024\tin-use\tunchanged-24h\n' "$t/tmp/plain_old" > "$WORK/inuse.row"
  cat "$common" "$plain" > "$WORK/inuse-match.ref.pairs"
  gen_ref "$WORK/inuse-match.ref.pairs" "$WORK/inuse-match.ref.out"
  gen_new "$common" "$ran" "$WORK/no-kept.rows" "$WORK/inuse-match.new.out"
  cat "$WORK/inuse.row" >> "$WORK/inuse-match.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/inuse-match.new.out'"
  write_stub "$WORK/refdir/inuse-match.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/inuse-match.ref.out'"
  expect_run 'in-use: a path both sides select, and the new side reports in use, matches' 0 'result: PASS' \
    "$WORK/refdir/inuse-match.ref" || status=1

  # Case: an in-use row the reference does not list. No live process holds it through a link this check reads, so D11
  # explains it by the new side's in-use row.
  gen_ref "$common" "$WORK/inuse-only.ref.out"
  gen_new "$common" "$ran" "$WORK/no-kept.rows" "$WORK/inuse-only.new.out"
  cat "$WORK/inuse.row" >> "$WORK/inuse-only.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/inuse-only.new.out'"
  write_stub "$WORK/refdir/inuse-only.ref" "$ref_stub" "${ref_body[@]}" "cat -- '$WORK/inuse-only.ref.out'"
  if expect_run 'in-use: a path only the new side selects, reported in use, is D11' 0 'result: PASS' \
    "$WORK/refdir/inuse-only.ref"; then
    expect_line D11 "$t/tmp/plain_old" || { printf 'self-test FAILED: D11 line for the in-use path\n' >&2; status=1; }
  else
    status=1
  fi

  # Case: the reference's own directory is excluded on both sides, so a new-side-only path under it passes.
  cat "$common" "$owned" > "$WORK/owned.new.pairs"
  gen_new "$WORK/owned.new.pairs" "$ran" "$WORK/no-kept.rows" "$WORK/owned.new.out"
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' "cat -- '$WORK/owned.new.out'"
  expect_run 'the reference directory is excluded: a path under it does not fail the run' 0 'both sides): 1' \
    "$WORK/refdir/match.ref" || status=1

  # Case: the scale gate is absolute: the new list passes at 150 s and fails above it. Checked on the gate itself, since a
  # run that takes 150 s is too slow for a self-test.
  if scale_gate_passes 149.99 && scale_gate_passes 150 && ! scale_gate_passes 150.01; then
    printf 'self-test ok: scale gate passes at 149.99 s and 150 s and fails at 150.01 s\n'
  else
    printf 'self-test FAILED: the scale gate does not pass at 150 s and fail above it\n' >&2
    status=1
  fi
  # Case: the new list takes longer than the reference but well under 150 s. The gate passes: the reference's time does
  # not gate.
  write_stub "$WORK/bin/charliebot" '[ "$*" = "disk-sweep list" ] || exit 2' 'sleep 1' "cat -- '$WORK/match.new.out'"
  expect_run 'scale gate: a new list slower than the reference but under 150 s passes' 0 'scale gate: PASS' \
    "$WORK/refdir/match.ref" || status=1

  # Case: the reference assigns MODE=APPLY by default. The tool refuses before it runs the script.
  write_stub "$WORK/refdir/apply.ref" 'MODE=APPLY' "touch -- '$WORK/apply.ran'" "${ref_body[@]}" \
    "cat -- '$WORK/match.ref.out'"
  expect_run 'refuse: the reference is not provably in list mode' 2 'cannot confirm list mode' "$WORK/refdir/apply.ref" \
    || status=1
  if [ -e "$WORK/apply.ran" ]; then
    printf 'self-test FAILED: the refused reference ran\n' >&2
    status=1
  fi

  # Case: no argument, and a reference path that is not an executable file.
  expect_run 'usage: no argument' 2 'usage:' || status=1
  expect_run 'input: the reference path is missing' 2 'not an executable file' "$WORK/no-such-reference" || status=1

  # Case: the new side fails. The run stops with its error and no comparison.
  write_stub "$WORK/bin/charliebot" 'exit 3'
  expect_run 'side failure: the new list exits non-zero' 2 'charliebot disk-sweep list failed (exit 3)' \
    "$WORK/refdir/match.ref" || status=1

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
