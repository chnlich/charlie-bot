# The port-holder naming of a serve trial: which process holds the trial's port, and whether this trial started it. A
# caller sources this file, and its functions read the caller's CHOSEN_PORT, SERVER_PID, SERVER_LOG, IN_CALLER_SCOPE and
# SERVE_UNIT, and the caller's own pid $$. This file defines functions only.

# port_listeners prints the `ss` line of each listening socket on the trial's port, with its socket inode (-e). The
# lines name no owner, and the check does not ask ss for one: `ss -p` reads the fds of every process before it dumps
# the sockets, so a listener bound during that read is listed without its owner. Ownership comes from the fd tables
# of the trial's processes instead (server_tree_pids and unproven_holders).
port_listeners() {
  ss -H -ltne "sport = :$CHOSEN_PORT"
}

# listener_inode LINE prints the socket inode of one `ss -e` line. A line without an inode fails: no proof exists.
listener_inode() {
  local inode
  inode=$(sed -n 's/.* ino:\([0-9]*\).*/\1/p' <<<"$1")
  [[ -n $inode ]] || return 1
  printf '%s' "$inode"
}

# server_tree_pids prints the pid of the trial's server process and of each process it started, descendants included.
# pgrep -P exits 1 for a process without children, which is not an error.
server_tree_pids() {
  local -a queue=("$SERVER_PID")
  local pid children status
  while (( ${#queue[@]} > 0 )); do
    pid=${queue[0]}
    queue=("${queue[@]:1}")
    printf '%s\n' "$pid"
    children=$(pgrep -P "$pid")
    status=$?
    (( status == 0 || status == 1 )) || return 1
    queue+=($children)
  done
}

# unproven_holders LISTENERS TREE prints the CAUSE text (holder_cause) of each listening line that the trial's own
# processes do not prove, one per line. The fd proof: a process of TREE holds a socket when its fd table lists the
# socket's inode. Only the trial's processes are read, so the proof admits nothing else. A listener that holder_cause
# finds to be this trial's own server (holder_is_own) prints nothing. It fails when a line has no socket inode. It
# returns 3 when a listener has closed since the poll read it, or when an owner read that began while the server was
# starting names no owner: either way the poll reads the port again.
#
# The proof reads the listing that `ls -l` prints, not its exit status. A server closes fds while it runs, and `ls`
# exits 1 when an fd closes between its read of the fd directory and its read of that fd's link. It still lists every
# other fd, the held listener included, so the exit status says nothing about the listener.
unproven_holders() {
  local listeners=$1 tree=$2 line inode pid proven cause status fds
  while IFS= read -r line; do
    inode=$(listener_inode "$line") || return 1
    proven=0
    for pid in $tree; do
      fds=$(ls -l "/proc/$pid/fd" 2>/dev/null)
      if grep -F "socket:[$inode]" >/dev/null <<<"$fds"; then
        proven=1
        break
      fi
    done
    if (( proven == 0 )); then
      cause=$(holder_cause "$line" "$inode" "$tree")
      status=$?
      if (( status == 3 )); then
        return 3
      fi
      if (( status == 0 )); then
        printf '%s\n' "$cause"
      fi
    fi
  done <<<"$listeners"
}

# holder_pid LINE INODE prints the pid that `ss -p -e` names for the socket inode of one `ss -e` line, or nothing when
# ss lists the socket with no pid. It fails when ss cannot list the sockets. It returns 3 when ss no longer lists the
# inode: the listener closed after the poll read it. The pid is checked against the trial's tree by holder_is_own, and
# it selects the holder's trial when the holder is another trial's.
holder_pid() {
  local line=$1 inode=$2 named named_line
  if ! named=$(ss -H -ltnpe "sport = :$CHOSEN_PORT"); then
    return 1
  fi
  while IFS= read -r named_line; do
    [[ $named_line =~ (^|[[:space:]])ino:${inode}([[:space:]]|$) ]] || continue
    sed -n 's/.*pid=\([0-9]*\).*/\1/p' <<<"$named_line"
    return 0
  done <<<"$named"
  return 3
}

# holder_text LINE PID describes the process that holds the socket of one `ss -e` line: its pid, command line and
# working directory. An empty PID means `ss -p` lists the socket with no pid: a holder this user cannot name.
holder_text() {
  local line=$1 pid=$2
  if [[ -z $pid ]]; then
    printf 'a process this user cannot name (%s)' "$line"
    return 0
  fi
  printf 'pid %s %s (cwd %s)' "$pid" "$({ tr '\0' ' ' <"/proc/$pid/cmdline"; } 2>/dev/null)" \
    "$(readlink "/proc/$pid/cwd" 2>/dev/null)"
}

# holder_trial_pid PID prints the pid of the trial that started PID: each trial gives its server
# CHARLIEBOT_RELEASE_TRIAL_PID, its own pid, in the server's environment. It prints nothing for a process that no trial
# started, or whose environment this user cannot read.
holder_trial_pid() {
  { tr '\0' '\n' <"/proc/$1/environ"; } 2>/dev/null | sed -n 's/^CHARLIEBOT_RELEASE_TRIAL_PID=//p'
}

# trial_holder_text PID names a trial's server that holds the port: its pid, its binary, its scope and its working
# directory. The scope is the leaf of the process's cgroup: the serve unit of a scoped trial, or the caller's cgroup.
trial_holder_text() {
  local pid=$1 cmdline cgroup
  cmdline=$({ tr '\0' ' ' <"/proc/$pid/cmdline"; } 2>/dev/null)
  cgroup=$(sed -n 's/^0:://p' "/proc/$pid/cgroup" 2>/dev/null)
  printf 'pid %s, binary %s, scope %s (cwd %s)' "$pid" "${cmdline%% *}" "${cgroup##*/}" \
    "$(readlink "/proc/$pid/cwd" 2>/dev/null)"
}

# holder_is_own PID TREE succeeds when PID is this trial's own server: a process of TREE, which the trial started, a
# process that carries this trial's pid as CHARLIEBOT_RELEASE_TRIAL_PID, or a process in this trial's serve scope. A
# caller scope (IN_CALLER_SCOPE) has no serve scope of its own, so the scope rule does not apply there.
holder_is_own() {
  local pid=$1 tree=$2 member cgroup
  for member in $tree; do
    if [[ $member == "$pid" ]]; then
      return 0
    fi
  done
  if [[ $(holder_trial_pid "$pid") == "$$" ]]; then
    return 0
  fi
  (( IN_CALLER_SCOPE == 0 )) || return 1
  cgroup=$(sed -n 's/^0:://p' "/proc/$pid/cgroup" 2>/dev/null)
  [[ ${cgroup##*/} == "$SERVE_UNIT.scope" ]]
}

# server_starting succeeds while the trial's server still runs and has not logged server_ready, the line start_server
# waits for. A server that has exited is not starting: a listener it does not prove is named at once, as before.
server_starting() {
  local state
  state=$(process_state "$SERVER_PID")
  [[ -n $state && $state != *Z* ]] && ! grep -qE '[[:space:]]server_ready[[:space:]]' "$SERVER_LOG"
}

# holder_cause LINE INODE TREE prints the CAUSE text of one listener that no process of TREE proves. It returns 3 and
# prints nothing when `ss -p` no longer lists the listener, or when an owner read that began while the server was
# starting lists it with no owner. The server can log server_ready while that read runs, so server_starting is asked
# before the read: asked after it, it would judge an answer from the start as one about a ready server. It returns 4
# and prints nothing when the holder is this trial's own server (holder_is_own). A holder that another trial started
# names that trial's pid. When that trial has ended, the holder is a teardown defect: a trial stops its server before
# it ends, so a server that still holds the port outlived its trial. When that trial still runs, the holder is a side
# that serves at the same time. A holder no trial started keeps the generic text.
holder_cause() {
  local line=$1 inode=$2 tree=$3 starting=0 pid status trial holder trial_state
  if server_starting; then
    starting=1
  fi
  pid=$(holder_pid "$line" "$inode")
  status=$?
  if (( status == 3 )); then
    return 3
  fi
  if (( status != 0 )); then
    printf '%s' "port $CHOSEN_PORT is held by another process, so this trial's server cannot bind it: " \
      "a listener ss could not name ($line)"
    return 0
  fi
  if [[ -z $pid ]] && (( starting == 1 )); then
    return 3
  fi
  if [[ -n $pid ]] && holder_is_own "$pid" "$tree"; then
    return 4
  fi
  trial=
  if [[ -n $pid ]]; then
    trial=$(holder_trial_pid "$pid")
  fi
  if [[ -z $trial ]]; then
    printf '%s' "port $CHOSEN_PORT is held by another process, so this trial's server cannot bind it: " \
      "$(holder_text "$line" "$pid")"
    return 0
  fi
  holder=$(trial_holder_text "$pid")
  trial_state=$(process_state "$trial")
  if [[ -n $trial_state && $trial_state != *Z* ]]; then
    printf '%s' "port $CHOSEN_PORT is held by another process, so this trial's server cannot bind it: $holder, " \
      "the server of trial pid $trial, which still runs: a side serving at the same time holds the port"
  else
    printf '%s' "teardown defect: port $CHOSEN_PORT is held by $holder, " \
      "the server of trial pid $trial, which has ended and left its server running"
  fi
}
