# The systemd-oomd preference of a serve trial's scope, and the preflight that proves the preference reaches the scope's
# cgroup. A caller sources this file. Its preflight reads the caller's SERVE_MEMORY_MAX, CGROUP_ROOT and HELPER_CLI and
# calls the caller's preflight_fail. The helper CLI runs the probe's xattr verb; trial.sh's header gives the split rule.
# The caller starts the serve scope with -p "ManagedOOMPreference=$SERVE_OOM_PREFERENCE". This file defines constants
# and functions only.

# The serve scope's systemd-oomd preference. ManagedOOMPreference=avoid makes the user manager set user.oomd_avoid=1 on
# the scope's cgroup, and systemd-oomd then selects that cgroup only when no other candidate is viable. systemd 255
# reads the attribute for a candidate owned by root or by the owner of the monitored ancestor (src/oom/oomd-util.c,
# oomd_fetch_cgroup_oom_preference): the scope and user@<uid>.service share their owner, so the attribute is read.
readonly SERVE_OOM_PREFERENCE=avoid
readonly OOMD_AVOID_XATTR=user.oomd_avoid
# When the memory pressure of user@<uid>.service passes its limit (50 % on host3), systemd-oomd picks one of our own
# cgroups instead of the serve scope. These are the candidates, named by unit pattern as `systemctl --user list-units`
# shows them on host3:
#   charliebot-round-*        a round's cgroup directory under user@<uid>.service, which list-units does not show
#   improve-<direction>.scope a round's scope, which runs the round's agent and browser check (ux's is improve-ux)
#   charliebot-sess-*         an agent's session cgroup directory under charliebot.slice/charliebot-agents.slice
#   charliebot-fg-*.service   a foreground call's guard unit
#   release-lab-*.scope       the release lab's scope, which runs its flow and stand-in server (dev/release-lab/run.sh)

# OOMD_PROBE_COMMAND runs inside a probe scope as `bash -c`, with the helper CLI, the cgroup root and the attribute name
# as its arguments. It finds the scope's own cgroup in /proc/self/cgroup, reads the attribute there
# with `release-helper xattr`, and prints the cgroup path and the value. A missing attribute or a failed read stops the
# probe, and the verb's line on stderr names which it was.
readonly OOMD_PROBE_COMMAND='cgroup=$(sed -n "s/^0:://p" /proc/self/cgroup)
value=$("$1" release-helper xattr "$2$cgroup" "$3") || exit
printf "%s %s\n" "$cgroup" "$value"'

# oomd_preflight starts a probe scope with the serve scope's cap and preference. The probe's process reads the attribute
# on the cgroup it runs in, so the value answers for the cgroup that the serve scope gets. It refuses (the caller's
# preflight_fail, exit 2) when the probe does not start, when the attribute is missing or unreadable, and when the value
# is not 1.
oomd_preflight() {
  local oomd_probe oomd_cgroup oomd_value
  if ! oomd_probe=$(systemd-run --user --scope --quiet -p "MemoryMax=$SERVE_MEMORY_MAX" \
    -p "ManagedOOMPreference=$SERVE_OOM_PREFERENCE" --unit="charliebot-release-trial-serve-probe-$$" \
    bash -c "$OOMD_PROBE_COMMAND" oomd-probe "$HELPER_CLI" "$CGROUP_ROOT" "$OOMD_AVOID_XATTR"); then
    preflight_fail "the serve scope probe reads $OOMD_AVOID_XATTR on its own cgroup"
  fi
  read -r oomd_cgroup oomd_value <<<"$oomd_probe"
  if [[ $oomd_value != 1 ]]; then
    preflight_fail "$OOMD_AVOID_XATTR on the serve scope's cgroup $oomd_cgroup reads '$oomd_value', not 1"
  fi
}
