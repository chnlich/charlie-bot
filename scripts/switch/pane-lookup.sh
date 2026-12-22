# The tmux pane that runs the server: scripts/switch-server.sh sources this file and types Ctrl-C into the pane that
# pane_of_pid names. It calls `tm`, the switch's tmux wrapper.

# pane_of_pid PID: the pane whose shell is an ancestor of PID, else the pane that pane_of_terminal finds.
pane_of_pid() {
  local pid=$1 panes pane
  panes="$(tm list-panes -a -F '#{pane_pid} #{pane_id}' 2> /dev/null)"
  while [ "${pid:-0}" -gt 1 ]; do
    pane="$(awk -v p="$pid" '$1 == p { print $2 }' <<<"$panes")"
    if [ -n "$pane" ]; then
      echo "$pane"
      return 0
    fi
    pid="$(ps -o ppid= -p "$pid" | tr -d ' ')"
  done
  pane_of_terminal "$1"
}

# pane_of_terminal PID: the pane for a server with no pane among its ancestors. start-server.sh runs the server as one
# side of a pipeline, in a subshell, so a subshell that ends leaves the server to the user manager's subreaper. The
# server is still the pane's when all of these hold: its terminal is the pane's tty, its process group is that
# terminal's foreground group (the group a typed Ctrl-C reaches), and that group holds a start-server.sh that the
# pane's shell started.
pane_of_terminal() {
  local tty pgrp tpgid pane_pid pane member
  read -r tty pgrp tpgid < <(ps -o tty=,pgrp=,tpgid= -p "$1") || return 1
  [ "$pgrp" = "$tpgid" ] || return 1
  read -r pane_pid pane < <(tm list-panes -a -F '#{pane_tty} #{pane_pid} #{pane_id}' 2> /dev/null \
    | awk -v t="/dev/$tty" '$1 == t { print $2, $3 }') || return 1
  for member in $(pgrep -g "$pgrp"); do
    [ "$(ps -o ppid= -p "$member" | tr -d ' ')" = "$pane_pid" ] || continue
    if grep -qzE '(^|/)start-server\.sh$' "/proc/$member/cmdline" 2> /dev/null; then
      echo "$pane"
      return 0
    fi
  done
  return 1
}
