# The evidence copy of remote-launch.sh: copy_evidence brings one direction's evidence from the improve host into this
# host's evidence root. The launch calls it at its start, at the end of a lost round and at its end.
#
# Sourced, not run: this file defines the copy and runs nothing. The launch sets the variables that copy_evidence
# reads: direction, HOME_DIR, REMOTE_HOST, SCRIPT_DIR, STDERR_PREFIX, TEMP_ROOT, EVIDENCE_SSH_ATTEMPTS,
# EVIDENCE_SSH_PAUSE_SECONDS and evidence_age_hours (evidence-age.sh). The copy's remote work runs in a `bash -c` that
# sources this file and evidence-age.sh, so every function below is defined there too.
#
# The host's evidence root is listed one level deep, and each directory there is a round. A settled round costs nothing
# on a later copy: no listing, no transfer and no age check. A round is settled by its name on one line in the index on
# this host, $HOME_DIR/improve/<direction>/evidence/.copy-state. The copy writes that line after the local copy matches
# the host's listing, or after the age line (evidence-age.sh) excludes the round.
# An unsettled round is listed in its own call, newest first, and the entries that its local copy lacks transfer in the
# round's own call. A round settles after the age line excludes it or its comparison finds no missing entries after any
# needed transfer succeeds. A bound that stops the copy leaves each earlier round settled. A transfer that a bound or a
# dropped connection stops writes no line for its round, so the next copy lists and transfers what is still missing; the
# files that arrived already match the host's sizes and do not transfer again. A top-level file of the root is compared
# by size on every copy.
#
# The newest round, the greatest start stamp (YYYYMMDDTHHMMZ), gets no line: a round of this direction may still run,
# and the newest is the round that runs or ran last. Every copy lists and transfers it.
#
# The disk sweep removes a round from this host at its age line, and the index keeps the round's line, so a copy does
# not bring the round back. To copy a round again, delete its line from the index.

# copy_evidence <limit seconds>: copy the direction's evidence within the limit. A stop by the limit or a failed call
# ends the copy with its status; the message names the step that was running and the status's cause. The launch goes on
# with its round.
copy_evidence() {
  local limit=$1
  local local_evidence="$HOME_DIR/improve/$direction/evidence"
  mkdir -p -- "$local_evidence"
  local remote_evidence='$HOME/improve/'"$direction"'/evidence'
  local work step cause status=0
  work=$(mktemp -d "$TEMP_ROOT/improve-evidence.XXXXXXXX") || fail 1 'cannot make the evidence copy directory'
  printf '%s' 'starting the copy' >"$work/step"
  set +e
  timeout --kill-after=5 "$limit" bash -c '
    set -euo pipefail
    source "$1"
    source "$2"
    shift 2
    evidence_copy_run "$@"
  ' copy "$SCRIPT_DIR/evidence-copy.sh" "$SCRIPT_DIR/evidence-age.sh" \
    "$REMOTE_HOST" "$remote_evidence" "$local_evidence" "$work" \
    "$EVIDENCE_SSH_ATTEMPTS" "$EVIDENCE_SSH_PAUSE_SECONDS" "$evidence_age_hours" 3>&-
  status=$?
  set -e
  if (( status != 0 )); then
    step=$(<"$work/step")
    case $status in
      124 | 137) cause="the copy's $limit s limit ended it" ;;
      255) cause='ssh exited 255' ;;
      *) cause="the command exited $status" ;;
    esac
    printf '%s the evidence copy stopped (status %s) while %s: %s; the next launch copies the rest\n' \
      "$STDERR_PREFIX" "$status" "$step" "$cause" >&2
  fi
  rm -rf -- "$work"
}

# evidence_copy_run <host> <remote root> <local root> <work> <ssh attempts> <ssh pause> <age hours>: the copy itself,
# run by copy_evidence in its timed shell. A failed step ends the shell with its status. Before each step the shell
# writes the step's name to <work>/step, which copy_evidence reads when the copy stops.
evidence_copy_run() {
  local host=$1 remote=$2 root=$3 work=$4 attempts=$5 pause=$6 age_hours=$7
  # Names compare in the C collation, where a stamp's digits order as their dates do.
  local LC_COLLATE=C
  # A round's start stamp: the date and the UTC minute, as side-env.sh names it (YYYYMMDDTHHMMZ); a second may follow.
  local stamp_pattern='^[0-9]{8}T[0-9]{4}([0-9]{2})?Z$'
  local index="$root/.copy-state" name newest= round entries
  local -a units=()
  local -A settled=()
  local now_seconds now_nanoseconds cutoff_seconds
  if [[ -n $age_hours ]]; then
    read -r now_seconds now_nanoseconds <<<"$(date +'%s %N')"
    cutoff_seconds=$(( now_seconds - age_hours * 3600 ))
  fi
  if [[ -f $index ]]; then
    while read -r name; do
      settled["$name"]=1
    done <"$index"
  fi

  printf '%s' 'listing the evidence root' >"$work/step"
  evidence_retry "$attempts" "$pause" evidence_list_root "$host" "$remote" "$work/root.list"
  evidence_list_root_local "$root" "$work/root.local"
  evidence_missing "$work/root.list" "$work/root.local" "$work/root.transfer" skip
  if [[ -s $work/root.transfer ]]; then
    printf '%s' "sending the root's files" >"$work/step"
    evidence_retry "$attempts" "$pause" evidence_send "$host" "$remote" "$root" "$work/root.transfer"
  fi

  # The directories in descending C-locale order: the stamped rounds come newest first. The newest stamp compares
  # without its Z, so a name that carries a second sorts after the minute it follows.
  mapfile -d '' -t units < <(evidence_directories "$work/root.list" | LC_ALL=C sort -rz)
  for name in "${units[@]}"; do
    if [[ $name =~ $stamp_pattern ]] && [[ -z $newest || ${name%Z} > ${newest%Z} ]]; then
      newest=$name
    fi
  done

  for round in "${units[@]}"; do
    if [[ -n ${settled["$round"]-} ]]; then
      continue
    fi
    printf '%s' "listing round $round" >"$work/step"
    evidence_retry "$attempts" "$pause" evidence_list_round "$host" "$remote" "$round" "$work/round.list"
    evidence_split_round "$work/round.list" "$work/round.ages" "$work/round.entries"
    entries=$work/round.entries
    if [[ -n $age_hours ]]; then
      filter_rounds_within_line "$work/round.ages" "$work/round.entries" "$cutoff_seconds" "$now_nanoseconds" \
        >"$work/round.kept"
      entries=$work/round.kept
    fi
    if [[ ! -s $entries ]]; then
      [[ $round == "$newest" ]] || evidence_settle "$index" "$round"
      continue
    fi
    printf '%s' "comparing round $round" >"$work/step"
    evidence_list_local "$root" "$round" "$work/local.entries"
    evidence_missing "$entries" "$work/local.entries" "$work/transfer" compare
    if [[ -s $work/transfer ]]; then
      printf '%s' "sending round $round" >"$work/step"
      evidence_retry "$attempts" "$pause" evidence_send "$host" "$remote" "$root" "$work/transfer"
    fi
    [[ $round == "$newest" ]] || evidence_settle "$index" "$round"
  done
}

# evidence_retry <attempts> <pause> <command...>: run the command, and run it again while it exits 255, which ssh uses
# when its own transport fails, up to <attempts> attempts in all. Any other status ends the call at once, so a remote
# command keeps one attempt.
evidence_retry() {
  local attempts=$1 pause=$2 attempt status
  shift 2
  for (( attempt = 1; ; attempt++ )); do
    status=0
    "$@" || status=$?
    (( status == 255 && attempt < attempts )) || return "$status"
    sleep "$pause"
  done
}

# evidence_list_root <host> <remote root> <out>: the entries directly under the remote root, each as kind, size and
# name, NUL-terminated. Each attempt truncates <out>.
evidence_list_root() {
  ssh -n -T -o BatchMode=yes -o ConnectTimeout=10 "$1" \
    "if [ -d \"$2\" ]; then find \"$2\" -mindepth 1 -maxdepth 1 -printf \"%y\0%s\0%P\0\"; fi" >"$3"
}

# evidence_list_round <host> <remote root> <round> <out>: the round's directory and every entry under it, each as kind,
# size, modification time in seconds with a fraction, and path from the root, NUL-terminated. The round is named by the
# root listing, so a missing round fails the call.
evidence_list_round() {
  local quoted
  printf -v quoted '%q' "$3"
  ssh -n -T -o BatchMode=yes -o ConnectTimeout=10 "$1" \
    "cd \"$2\" && find $quoted -printf \"%y\0%s\0%T@\0%p\0\"" >"$4"
}

# evidence_split_round <listing> <ages out> <entries out>: write a round's listing as two files. The ages file holds
# each entry's modification time and path, which filter_rounds_within_line reads. The entries file holds each entry's
# kind, size and path, which the copy compares with the local copy.
evidence_split_round() {
  gawk -v RS='\0' -v ORS='\0' -v ages="$2" -v entries="$3" '
    { slot = (FNR - 1) % 4; field[slot] = $0 }
    slot == 3 {
      print field[2] " " field[3] > ages
      print field[0] > entries
      print field[1] > entries
      print field[3] > entries
    }
  ' "$1"
}

# evidence_list_local <local root> <round> <out>: the local copy of the round, listed as the host's listing gives its
# entries: kind, size and path. A round the local root lacks gives an empty listing.
evidence_list_local() {
  if [[ -d "$1/$2" ]]; then
    (cd -- "$1" && find "$2" -printf '%y\0%s\0%p\0') >"$3"
  else
    : >"$3"
  fi
}

# evidence_list_root_local <local root> <out>: the entries directly under the local root, each as kind, size and name.
evidence_list_root_local() {
  (cd -- "$1" && find . -mindepth 1 -maxdepth 1 -printf '%y\0%s\0%P\0') >"$2"
}

# evidence_directories <listing>: the names of the directories in a listing of kind, size and name records, each
# NUL-terminated. These are the rounds of the root listing.
evidence_directories() {
  local kind _size name
  while IFS= read -r -d '' kind && IFS= read -r -d '' _size && IFS= read -r -d '' name; do
    if [[ $kind == d ]]; then
      printf '%s\0' "$name"
    fi
  done <"$1"
}

# evidence_missing <remote entries> <local entries> <transfer out> <directories>: write the names that the local copy
# lacks, NUL-terminated: a file whose local copy is absent or of another size, a directory whose local copy is absent,
# and any other kind of entry. Both listings hold kind, size and path records, so a directory's local copy shows in the
# local listing and no stat runs here. The directories argument is `compare` or `skip`: the root's listing skips its
# directories, which are rounds that the copy settles on their own. gawk reads the records, because a round of many
# entries takes longer to compare in a bash loop than the copy's bound allows.
evidence_missing() {
  gawk -v RS='\0' -v ORS='\0' -v local_entries="$2" -v directories="$4" '
    FILENAME == local_entries {
      slot = (FNR - 1) % 3
      local_field[slot] = $0
      if (slot == 2 && local_field[0] == "f") {
        local_size[local_field[2]] = local_field[1]
      }
      if (slot == 2 && local_field[0] == "d") {
        local_dir[local_field[2]] = 1
      }
      next
    }
    {
      slot = (FNR - 1) % 3
      field[slot] = $0
      if (slot != 2) {
        next
      }
      if (field[0] == "d") {
        if (directories == "compare" && !(field[2] in local_dir)) {
          print field[2]
        }
      } else if (field[0] == "f") {
        if (!(field[2] in local_size) || local_size[field[2]] != field[1]) {
          print field[2]
        }
      } else {
        print field[2]
      }
    }
  ' "$2" "$1" >"$3"
}

# evidence_send <host> <remote root> <local root> <names>: transfer the names from the remote root into the local root,
# as one tar stream. The status is the one of ssh when ssh failed: tar fails on the cut stream of a dropped ssh, and the
# pipeline status would name tar.
evidence_send() {
  local host=$1 remote=$2 root=$3 names=$4 statuses
  ssh -T -o BatchMode=yes -o ConnectTimeout=10 "$host" \
    "tar -C \"$remote\" -cf - --null --no-recursion -T -" <"$names" | tar -C "$root" -xf -
  statuses=("${PIPESTATUS[@]}")
  (( statuses[0] == 0 )) || return "${statuses[0]}"
  return "${statuses[1]}"
}

# evidence_settle <index> <round>: record a round in the index after it is settled.
evidence_settle() {
  printf '%s\n' "$2" >>"$1"
}
