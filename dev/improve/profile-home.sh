# A CharlieBot profile home on this host, for the round's start. remote-runner.sh sources this file from its launch
# directory and calls profile_home_is_live before the round starts.
#
# profile_home_is_live <dir>: exit 0 when a process on this host runs with CHARLIEBOT_HOME set to <dir>, works in <dir>,
# or holds a file open under <dir>; exit 1 when none does. A directory that no process uses is a dormant copy, and it
# does not refuse a round. The scan reads /proc, so it sees the processes that this user can read.
profile_home_is_live() {
  local dir=$1
  # environ holds NUL-separated entries, so -z makes each entry one record for -x.
  grep -qzxF -- "CHARLIEBOT_HOME=$dir" /proc/[0-9]*/environ 2>/dev/null && return 0
  [[ -n $(find /proc/[0-9]*/cwd /proc/[0-9]*/fd/* -maxdepth 0 \( -lname "$dir" -o -lname "$dir/*" \) -print -quit \
    2>/dev/null) ]]
}
