#!/usr/bin/env bash
# The build slots as the host choice sees them: which command takes one, and how many a build host has free.
#
# Sourced by run.sh after common.sh. A host's slots are the slot-<n>.lock files that setup.sh creates, and
# remote-exec.pl holds one by flock while a command runs.

# Whether the command takes a build slot on its host: the rule of cargo_capable in remote-exec.pl, which takes it.
remote_run_command_takes_slot() {
  local word
  if [[ $1 == cargo ]]; then
    [[ ${2-} != fmt ]]
    return
  fi
  for word in "$@"; do
    [[ $word == --cargo-build ]] && return 0
  done
  [[ $1 == uv && ( ${2-} == run || ${2-} == sync ) ]]
}

# The part of the host probe that sets the remote shell's s to the number of free slots, "-" when it cannot be read. It
# takes no lock: a slot is held when /proc/locks lists a flock on the slot file's device and inode.
remote_run_slot_probe_command() {
  local base=$REMOTE_RUN_REMOTE_BASE
  cat <<EOF
s=; set -- "\$HOME/$base/slots/"slot-*.lock; [ -f "\$1" ] && [ -r /proc/locks ] && \
s=\$(stat -c '%Hd %Ld %i' "\$@" | awk 'NR == FNR { if (\$0 !~ /^[0-9]+ [0-9]+ [0-9]+\$/) { bad = 1; exit 1 }; \
slot[sprintf("%02x:%02x:%s", \$1, \$2, \$3)] = 1; n++; next } \
\$2 == "FLOCK" && (\$6 in slot) { held[\$6] = 1 } \
END { if (bad || !n) exit 1; for (k in held) n--; print n }' - /proc/locks) || s=; s=\${s:--}
EOF
}
