#!/usr/bin/env bash
# The task owners of the worktrees that dev/improve/inflight-files.sh judges. The script sources this file beside
# it, and the improve runner reaches it through the script, so the kit and the launch payload both ship it.
#
# A worktree's owner is the task whose run record names the worktree's path. The worktree directory's name carries
# the tag of the run that created it, `charliebot-task-<unix time>-<first 8 characters of that run id>`, and that
# run's record sits in a directory under `<session>/data/runs/` whose name starts with the tag. So each candidate is
# resolved from the run directories that start with its tag, and only their records are opened. A candidate that no
# tagged run names has no owner: the caller judges it as a worktree that no task names.
#
# Thread records are not read. No code on main writes one (`thread_metadata_path` has no caller outside the tests),
# so a walk for them would only reach records that no current worktree names. dev/improve/landing.md, Step 3, states
# the check that would bring the walk back.
#
# An owner's state comes from the task store's event history (task_store_state), not from the run's end. A task with no
# lifecycle event is open.
#
# Sourced, the file defines the functions below and runs nothing.
source "$(dirname "${BASH_SOURCE[0]}")/launch-parallel.sh"

# Read the task store's newest lifecycle event: task_closed closes it, and task_reopened or clone_start opens it.
# No lifecycle event means open, as in Store::task_state_fast. Only the lines that name one of those three events are
# decoded: a line that names none cannot change the state, so a damaged chat line naming none does not stop the read.
task_store_state() {
  local session_home=$1
  local task_id=$2
  local session_dir="$session_home/sessions/$task_id"
  local state

  if ! state=$(perl -MJSON::PP -e '
    my ($session_dir, $task_id) = @ARGV;
    my $metadata_path = "$session_dir/metadata.json";
    open my $metadata_file, "<", $metadata_path or die "$metadata_path: $!\n";
    my $metadata_text = do { local $/; <$metadata_file> };
    my $metadata = eval { decode_json($metadata_text) };
    die "$metadata_path is invalid JSON: $@" if $@;
    die "$metadata_path is not a JSON object\n" unless ref($metadata) eq "HASH";
    die "$metadata_path names a different task\n" unless ($metadata->{id} // "") eq $task_id;

    my @logs;
    my $archive_dir = "$session_dir/data/archives";
    if (-e $archive_dir || -l $archive_dir) {
      opendir my $archives, $archive_dir or die "$archive_dir: $!\n";
      my @names = sort grep { /\Achat_events\..*\.jsonl\z/ } readdir $archives;
      closedir $archives or die "$archive_dir: $!\n";
      push @logs, map { "$archive_dir/$_" } @names;
    }
    my $live_log = "$session_dir/data/chat_events.jsonl";
    if (-e $live_log || -l $live_log) {
      die "$live_log is not a file\n" unless -f $live_log;
      push @logs, $live_log;
    }

    my $state = "open";
    for my $path (@logs) {
      open my $log, "<", $path or die "$path: $!\n";
      while (my $line = <$log>) {
        next unless $line =~ /task_closed|task_reopened|clone_start/;
        my $event = eval { decode_json($line) };
        die "$path has invalid event JSON: $@" if $@;
        die "$path has an event that is not a JSON object\n" unless ref($event) eq "HASH";
        my $type = $event->{type} // "";
        if ($type eq "task_closed") {
          $state = "closed";
        } elsif ($type eq "task_reopened" || $type eq "clone_start") {
          $state = "open";
        }
      }
      close $log or die "$path: $!\n";
    }
    print "$state\n";
  ' -- "$session_dir" "$task_id" 2>&1); then
    printf 'cannot read the task-state condition for task %s: %s\n' "$task_id" "$state" >&2
    exit 1
  fi
  printf '%s' "$state"
}

declare -A task_state_by_worktree=()

# Register a checkout whose owner the task store cannot name, together with the state its claims follow in the
# store's two states. The improve runner's clone scan resolves the state outside the store, from the scanned
# direction's own round: open while that round runs, closed when it does not, and the claimant rule's process
# check then decides.
mark_worktree_state() {
  task_state_by_worktree["$1"]=$2
}

# Print the run tag of a worktree whose directory name carries one, or nothing. The tag is the first 8 characters of the
# id of the run that created the worktree; the branch `charliebot/task-<unix time>-<tag>` keeps the same name with `/`
# replaced by `-`.
worktree_run_tag() {
  local name=${1##*/}

  if [[ $name =~ ^charliebot-task-[0-9]+-([0-9a-f]{8})$ ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  fi
}

# Print the record paths of a listing whose lines are `R<path>` for a readable record and `U<path>` for an unreadable
# one. An unreadable record stops the list with the message that names it.
readable_record_paths() {
  local listing=$1 unreadable

  if unreadable=$(grep -m1 '^U' <<<"$listing"); then
    printf 'cannot read the task-owner condition: %s is unreadable\n' "${unreadable#U}" >&2
    exit 1
  fi
  sed -n 's/^R//p' <<<"$listing"
}

# Print `<worktree><TAB><task id>` for each record on stdin that names a candidate and sits in a run directory whose
# name starts with that candidate's tag. The arguments are the sessions directory, then each candidate with its tag.
# A record's task id is the name of the session directory that holds it.
owner_lines() {
  perl -MJSON::PP -e '
    my ($sessions, @pairs) = @ARGV;
    my %tag_of = @pairs;
    while (<STDIN>) {
      chomp;
      my $path = $_;
      open my $file, "<", $path or die "$path: $!";
      local $/;
      my $record = decode_json(<$file>);
      die "$path is not a JSON object\n" unless ref($record) eq "HASH";
      my $worktree = $record->{worktree_path};
      next unless defined $worktree;
      die "$path field worktree_path is not a string\n" if ref($worktree);
      next unless defined $tag_of{$worktree};
      my @parts = split m{/}, substr($path, length($sessions) + 1);
      next unless index($parts[3], $tag_of{$worktree}) == 0;
      print "$worktree\t$parts[0]\n";
    }
  ' -- "$@"
}

# Resolve each candidate worktree to the task sessions whose tagged run records name it, then read each task's current
# state from its event history. The records supply ownership only; their timestamps do not decide whether work is live.
# A candidate with no tag, or with no tagged run that names it, has state no_task.
read_worktree_task_states() {
  if launch_parallel_on; then parallel_read_worktree_task_states "$@"; return; fi
  local session_home=$1
  shift
  local sessions candidate tag tagged_dirs run_dir record tagged_listing records owner_listing
  local worktree task_id owner_key owner_state task_state
  local -A owner_seen=() task_ids_by_worktree=()
  local -a tag_pairs=() tag_terms=()

  if (( $# == 0 )); then
    return 0
  fi
  if [[ -z $session_home ]]; then
    printf 'cannot read the task-owner condition: CHARLIEBOT_HOME is unset\n' >&2
    exit 1
  fi
  sessions="$session_home/sessions"
  if [[ ! -d $sessions ]]; then
    printf 'cannot read the task-owner condition: %s is missing\n' "$sessions" >&2
    exit 1
  fi
  for candidate in "$@"; do
    tag=$(worktree_run_tag "$candidate")
    if [[ -n $tag ]]; then
      tag_pairs+=("$candidate" "$tag")
      tag_terms+=(-o -name "$tag*")
    fi
  done

  # The run directories whose names start with a candidate's tag. The depth limit lists only those directories, so no
  # other run record is opened.
  if (( ${#tag_pairs[@]} > 0 )); then
    tagged_dirs=$(find "$sessions" -mindepth 4 -maxdepth 4 -type d -path '*/data/runs/*' \
      '(' "${tag_terms[@]:1}" ')' -print) || {
      printf 'cannot read the task-owner condition: cannot list %s\n' "$sessions" >&2
      exit 1
    }
    tagged_listing=
    while IFS= read -r run_dir; do
      [[ -n $run_dir ]] || continue
      record=$run_dir/metadata.json
      [[ -f $record && ! -L $record ]] || continue
      if [[ -r $record ]]; then
        tagged_listing+="R$record"$'\n'
      else
        tagged_listing+="U$record"$'\n'
      fi
    done <<<"$tagged_dirs"
    records=$(readable_record_paths "$tagged_listing") || exit 1
    if [[ -n $records ]]; then
      owner_listing=$(printf '%s\n' "$records" | owner_lines "$sessions" "${tag_pairs[@]}") || {
        printf 'cannot read the task-owner condition: a run or task record is unreadable or invalid\n' >&2
        exit 1
      }
      while IFS=$'\t' read -r worktree task_id; do
        [[ -n $worktree && -n $task_id ]] || continue
        owner_key="$worktree"$'\t'"$task_id"
        [[ -z "${owner_seen["$owner_key"]:-}" ]] || continue
        owner_seen["$owner_key"]=1
        task_ids_by_worktree["$worktree"]="${task_ids_by_worktree["$worktree"]:-}$task_id"$'\n'
      done <<<"$owner_listing"
    fi
  fi

  for candidate in "$@"; do
    if [[ -z "${task_ids_by_worktree["$candidate"]:-}" ]]; then
      task_state_by_worktree["$candidate"]=no_task
      continue
    fi
    task_state=closed
    while IFS= read -r task_id; do
      [[ -n $task_id ]] || continue
      owner_state=$(task_store_state "$session_home" "$task_id") || exit 1
      if [[ $owner_state == open ]]; then
        task_state=open
      elif [[ $owner_state != closed ]]; then
        printf 'cannot read the task-state condition for task %s: unknown state %s\n' "$task_id" "$owner_state" >&2
        exit 1
      fi
    done <<<"${task_ids_by_worktree["$candidate"]}"
    task_state_by_worktree["$candidate"]=$task_state
  done
}
