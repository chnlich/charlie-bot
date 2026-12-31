# The evidence copy of remote-launch.sh: copy_evidence brings one direction's evidence from the improve host into this
# host's evidence root. The launch calls it at its start, at the end of a lost round and at its end.
#
# Sourced, not run: this file defines the copy and runs nothing. The launch sets the variables that copy_evidence
# reads: direction, HOME_DIR, REMOTE_HOST, SCRIPT_DIR, STDERR_PREFIX, TEMP_ROOT, EVIDENCE_SSH_ATTEMPTS,
# EVIDENCE_SSH_PAUSE_SECONDS and evidence_age_hours (evidence-age.sh). The copy's remote work runs in a `bash -c` that
# sources this file and evidence-age.sh, so every function below is defined there too.
#
# The host's evidence root is listed one level deep, and each directory there is a round. Each copy lists the root,
# runs the rounds newest first, and then compares and sends the root's top-level files, so the rounds take the copy's
# bound before any archive does. A settled round costs nothing on a later copy: no listing, no transfer, no age check.
# A round is settled by its name on one line in the index on this host:
# $HOME_DIR/improve/<direction>/evidence/.copy-state.
# The copy writes that line after the local copy matches the host's listing, or after the age line (evidence-age.sh)
# excludes the round. An unsettled round is listed in its own call, and the entries that its local copy lacks transfer
# in the round's own call. A bound that stops the copy leaves each earlier round settled. A transfer that a bound or a
# dropped connection stops writes no line for its round, so the next copy lists and transfers what is still missing.
#
# Which size match is the completeness test. A size match records a file as complete only where the host no longer
# writes that file. Two cases qualify: a top-level file of the root (an archive, which each copy compares by size), and
# every file of a round that is closed. A round is closed once its launch-steps.log is in the evidence directory: the
# runner keeps the round's facts after the round's scope has ended, and keep_round_fact renames each fact into place
# only once it is whole. A round older than the newest start stamp (YYYYMMDDTHHMMZ or YYYYMMDDTHHMMSSZ) is settled on
# a size match, as the copy did before this change. The newest round may still run, so it is settled only once it is
# closed. Until then a size match decides only what the copy transfers, and no line records the round as complete.
#
# A transfer is one rsync over ssh (evidence_send). A file that the local copy holds short resumes from its current
# size: rsync compares the local part with the host's before it appends, so a part that differs is sent again whole.
#
# The disk sweep removes a round from this host at its age line, and the index keeps the round's line, so a copy does
# not bring the round back. To copy a round again, delete its line from the index.

# copy_evidence <limit seconds>: copy the direction's evidence within the limit. A stop by the limit or a failed call
# ends the copy with its status; the message names the step that was running, the status's cause and what is left (see
# evidence_left_summary). The launch goes on with its round.
copy_evidence() {
  local limit=$1
  local local_evidence="$HOME_DIR/improve/$direction/evidence"
  mkdir -p -- "$local_evidence"
  local remote_evidence='$HOME/improve/'"$direction"'/evidence'
  local work step cause left status=0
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
    left=$(evidence_left_summary "$work" "$local_evidence")
    printf '%s the evidence copy stopped (status %s) while %s: %s; left: %s; the next launch copies the rest\n' \
      "$STDERR_PREFIX" "$status" "$step" "$cause" "$left" >&2
  fi
  rm -rf -- "$work"
}

# evidence_copy_run <host> <remote root> <local root> <work> <ssh attempts> <ssh pause> <age hours>: the copy itself,
# run by copy_evidence in its timed shell. A failed step ends the shell with its status. Before each step the shell
# writes the step's name to <work>/step, which copy_evidence reads when the copy stops. Each completed listing is kept
# under <work>/listed, as the entries the copy holds to match, for evidence_left_summary.
evidence_copy_run() {
  local host=$1 remote=$2 root=$3 work=$4 attempts=$5 pause=$6 age_hours=$7
  # Names compare in the C collation, where a stamp's digits order as their dates do.
  local LC_COLLATE=C
  # A round's start stamp: the date and the UTC second, as side-env.sh names it (YYYYMMDDTHHMMSSZ); the minute form
  # (YYYYMMDDTHHMMZ) stays on the hosts.
  local stamp_pattern='^[0-9]{8}T[0-9]{4}([0-9]{2})?Z$'
  local index="$root/.copy-state" name newest= round entries closed
  local -a units=()
  local -A settled=()
  local now_seconds now_nanoseconds cutoff_seconds
  mkdir -p -- "$work/listed"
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
  cp -- "$work/root.list" "$work/listed/root"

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
    closed=0
    if evidence_round_closed "$work/round.entries" "$round"; then
      closed=1
    fi
    entries=$work/round.entries
    if [[ -n $age_hours ]]; then
      filter_rounds_within_line "$work/round.ages" "$work/round.entries" "$cutoff_seconds" "$now_nanoseconds" \
        >"$work/round.kept"
      entries=$work/round.kept
    fi
    cp -- "$entries" "$work/listed/$round"
    if [[ -s $entries ]]; then
      printf '%s' "comparing round $round" >"$work/step"
      evidence_list_local "$root" "$round" "$work/local.entries"
      evidence_missing "$entries" "$work/local.entries" "$work/transfer" compare
      if [[ -s $work/transfer ]]; then
        printf '%s' "sending round $round" >"$work/step"
        evidence_retry "$attempts" "$pause" evidence_send "$host" "$remote" "$root" "$work/transfer"
      fi
    fi
    if [[ $round != "$newest" || $closed == 1 ]]; then
      evidence_settle "$index" "$round"
    fi
  done

  printf '%s' 'comparing the evidence root' >"$work/step"
  evidence_list_root_local "$root" "$work/root.local"
  evidence_missing "$work/root.list" "$work/root.local" "$work/root.transfer" skip
  if [[ -s $work/root.transfer ]]; then
    printf '%s' "sending the root's files" >"$work/step"
    evidence_retry "$attempts" "$pause" evidence_send "$host" "$remote" "$root" "$work/root.transfer"
  fi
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

# evidence_send <host> <remote root> <local root> <names>: transfer the names from the remote root into the local
# root, in one rsync over ssh. --partial keeps a file that a stop leaves short, and --append-verify resumes it from its
# size after rsync checks the local part against the host's, so a part that differs is sent whole. --size-only skips a
# file of the host's size, as evidence_missing decides. rsync exits 12 when its ssh fails before or during the transfer,
# where ssh itself exits 255; the send returns 255 for it, so evidence_retry retries the transport failure as it did
# with ssh. The remote root is passed relative to the login home, where the host's command starts: rsync does not expand
# a ~ or a $HOME in a remote path, so the root's $HOME/ prefix is dropped.
evidence_send() {
  local host=$1 remote=$2 root=$3 names=$4 status=0 path
  path=${remote#\$HOME/}
  rsync --from0 --files-from="$names" --dirs --links --perms --times --partial --append-verify --size-only \
    -e 'ssh -T -o BatchMode=yes -o ConnectTimeout=10' "$host:$path/" "$root/" || status=$?
  (( status != 12 )) || status=255
  return "$status"
}

# evidence_round_closed <entries> <round>: succeed when the round's entries hold its launch-steps.log. The runner keeps
# that fact last of the mandatory facts, after the round's scope has ended (keep_round_facts in remote-runner.sh).
evidence_round_closed() {
  grep -qzxF -- "$2/launch-steps.log" "$1"
}

# evidence_left <remote entries> <local entries>: print `files bytes`, what the local copy still lacks of the remote
# entries. A file the local copy lacks or holds at another size counts; its bytes are the host's size, less the local
# part when the local copy holds a shorter file (a resume sends only the rest). Any other kind of entry except a
# directory counts as one file with no bytes, because evidence_missing sends it on every copy. Both listings hold kind,
# size and path records.
evidence_left() {
  gawk -v RS='\0' -v local_entries="$2" '
    FILENAME == local_entries {
      slot = (FNR - 1) % 3
      local_field[slot] = $0
      if (slot == 2 && local_field[0] == "f") {
        local_size[local_field[2]] = local_field[1] + 0
      }
      next
    }
    {
      slot = (FNR - 1) % 3
      field[slot] = $0
      if (slot != 2 || field[0] == "d") {
        next
      }
      if (field[0] != "f") {
        files++
      } else if (!(field[2] in local_size) || local_size[field[2]] != field[1] + 0) {
        files++
        if ((field[2] in local_size) && local_size[field[2]] < field[1] + 0) {
          bytes += field[1] + 0 - local_size[field[2]]
        } else {
          bytes += field[1] + 0
        }
      }
    }
    END { print files + 0, bytes + 0 }
  ' "$2" "$1"
}

# evidence_left_summary <work> <local root>: the copy's remaining work, for the message of a stop, as `F files, B bytes`
# over the completed listings in <work>/listed, read against the local root as it stands. A round that a listing did not
# reach and that is not settled counts as `R rounds not listed`. Without the root's listing the copy names no round, so
# the summary says so.
evidence_left_summary() {
  local work=$1 root=$2 name files=0 bytes=0 unlisted=0 entry_files entry_bytes
  local -a units=()
  if [[ ! -f $work/listed/root ]]; then
    printf '%s' 'unknown, the evidence root is not listed'
    return 0
  fi
  mapfile -d '' -t units < <(evidence_directories "$work/listed/root")
  evidence_list_root_local "$root" "$work/left.local"
  read -r entry_files entry_bytes < <(evidence_left "$work/listed/root" "$work/left.local")
  files=$(( files + entry_files ))
  bytes=$(( bytes + entry_bytes ))
  for name in "${units[@]}"; do
    if grep -qxF -- "$name" "$root/.copy-state" 2>/dev/null; then
      continue
    fi
    if [[ ! -f $work/listed/$name ]]; then
      unlisted=$(( unlisted + 1 ))
      continue
    fi
    evidence_list_local "$root" "$name" "$work/left.local"
    read -r entry_files entry_bytes < <(evidence_left "$work/listed/$name" "$work/left.local")
    files=$(( files + entry_files ))
    bytes=$(( bytes + entry_bytes ))
  done
  printf '%s files, %s bytes' "$files" "$bytes"
  if (( unlisted > 0 )); then
    printf '; %s rounds not listed' "$unlisted"
  fi
}

# evidence_settle <index> <round>: record a round in the index after it is settled.
evidence_settle() {
  printf '%s\n' "$2" >>"$1"
}
