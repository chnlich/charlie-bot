# The age line of this host's evidence root and the rounds of a remote evidence tree that the line covers.
#
# The disk sweep deletes a round from this host once the round's whole tree has been unchanged for longer than the
# unchanged_hours of a class whose roots list the evidence root. A copy-back of such a round would bring back what the
# sweep deletes, so the evidence copy (evidence-copy.sh) skips it. The line is read from host config here and kept
# nowhere else.
#
# Sourced, not run: this file defines functions and runs nothing. remote-launch.sh sources it for
# read_evidence_age_hours, and the evidence copy's bash -c sources it for filter_rounds_within_line, because the copy's
# remote calls run in that shell.

# read_evidence_age_hours <stderr file> <evidence root>: set evidence_age_hours to the age line, in hours, that
# `charliebot config get disk_sweep` gives the evidence root. A class counts when its roots list that directory (a
# leading `~` is $HOME, a trailing slash makes no difference) and its enabled switch is not false (true when the key is
# absent, as disk_sweep reads it). The class's name decides nothing. Several counting classes give their smallest
# unchanged_hours, because the first class to delete a round decides. No counting class leaves the line empty. A failed
# read, a section that does not parse, and a listing class whose switch is not true or false, or whose counting value is
# not a whole number of hours, each stop the launch through fail, before any copy. A class that does not list the
# directory stops nothing, whatever it holds. The command's stderr goes to the file, and fail quotes its first lines.
read_evidence_age_hours() {
  local errors=$1 evidence_root=$2 json
  evidence_age_hours=
  json=$(charliebot config get disk_sweep 2>"$errors") \
    || fail 1 'charliebot config get disk_sweep failed, so no evidence was copied:' "$(head -n 5 -- "$errors")"
  evidence_age_hours=$(jq -r --arg home "$HOME" --arg evidence_root "$evidence_root" '
    def directory: if . == "~" or startswith("~/") then $home + .[1:] else . end | sub("/+$"; "");
    if type != "object" then error("the output is not a JSON object") else . end
    | (if .classes == null then {}
       elif (.classes | type) != "object" then error("classes is not an object")
       else .classes end)
    | [ to_entries[]
        | .key as $name
        | .value
        | select(type == "object" and (.roots | type) == "array")
        | select(any(.roots[]; type == "string" and directory == ($evidence_root | directory)))
        | (if has("enabled") then .enabled else true end) as $enabled
        | if ($enabled | type) != "boolean" then error("classes.\($name).enabled is not true or false") else . end
        | select($enabled)
        | .unchanged_hours
        | if type != "number" or . < 0 or . != floor then
            error("classes.\($name).unchanged_hours is not a whole number of hours")
          else . end
      ]
    | min // ""' <<<"$json" 2>"$errors") \
    || fail 1 'the disk_sweep section does not parse, so no evidence was copied:' "$(head -n 5 -- "$errors")"
}

# filter_rounds_within_line <ages file> <listing file> <cutoff seconds> <cutoff nanoseconds>: print the listing without
# entries of rounds past the age line, and print every other listing record. The ages file holds one NUL-terminated
# record per evidence-root entry: its modification time in seconds with a fraction, a space, and its relative path.
# The listing holds three NUL-terminated fields per entry: kind, size and relative path. A round directory's first path
# component names the round, so its age is the newest modification time over its whole tree. A round is past the line
# when that age is before the cutoff, now minus the configured hours: the disk sweep's strict comparison,
# `now - newest > hours`. Top-level non-directories are not rounds and remain in the listing.
# Seconds and nanoseconds stay separate so a round at the exact cutoff is kept. One gawk pass avoids a bash loop over
# every entry, which takes longer than the copy's bound on a large tree. gawk is named because RS is a NUL byte.
filter_rounds_within_line() {
  gawk -v RS='\0' -v ORS='\0' -v ages="$1" -v cutoff_seconds="$3" -v cutoff_nanoseconds="$4" '
    FILENAME == ages {
      split_at = index($0, " ")
      stamp = substr($0, 1, split_at - 1)
      if (stamp !~ /^[0-9]+(\.[0-9]+)?$/) {
        printf "the evidence age listing holds an unreadable modification time: %s\n", stamp > "/dev/stderr"
        exit 1
      }
      dot = index(stamp, ".")
      stamp_seconds = dot ? substr(stamp, 1, dot - 1) : stamp
      stamp_fraction = dot ? substr(stamp, dot + 1) : ""
      stamp_nanoseconds = substr(stamp_fraction "000000000", 1, 9) + 0
      round = substr($0, split_at + 1)
      sub(/\/.*/, "", round)
      if (!(round in newest_seconds) || stamp_seconds + 0 > newest_seconds[round] ||
          (stamp_seconds + 0 == newest_seconds[round] && stamp_nanoseconds > newest_nanoseconds[round])) {
        newest_seconds[round] = stamp_seconds + 0
        newest_nanoseconds[round] = stamp_nanoseconds
      }
      next
    }
    !decided {
      decided = 1
      for (round in newest_seconds) {
        if (newest_seconds[round] < cutoff_seconds + 0 ||
            (newest_seconds[round] == cutoff_seconds + 0 && newest_nanoseconds[round] < cutoff_nanoseconds + 0)) {
          past[round] = 1
        }
      }
    }
    {
      field[(FNR - 1) % 3] = $0
      if ((FNR - 1) % 3 == 2) {
        round = field[2]
        sub(/\/.*/, "", round)
        if ((field[0] != "d" && index(field[2], "/") == 0) || !(round in past)) {
          print field[0]
          print field[1]
          print field[2]
        }
      }
    }
  ' "$1" "$2"
}
