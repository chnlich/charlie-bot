# The systemd-oomd preference of a serve trial's scope, and the preflight that proves the preference reaches the scope's
# cgroup. A caller sources this file. Its preflight reads the caller's SERVE_MEMORY_MAX and CGROUP_ROOT and calls the
# caller's preflight_fail; the caller starts the serve scope with -p "ManagedOOMPreference=$SERVE_OOM_PREFERENCE". This
# file defines constants and functions only.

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

# OOMD_AVOID_READER runs inside a scope. It prints the scope's cgroup path, under the cgroup root in its first argument,
# and the value of the extended attribute named in its second argument there, or `missing` when the attribute is unset.
readonly OOMD_AVOID_READER='import errno, os, sys
cgroup = next(line[3:].strip() for line in open("/proc/self/cgroup") if line.startswith("0::"))
path = sys.argv[1] + cgroup
try:
    value = os.getxattr(path, sys.argv[2]).decode()
except OSError as error:
    if error.errno != errno.ENODATA:
        raise
    value = "missing"
print(path, value)'

# oomd_preflight starts a probe scope with the serve scope's cap and preference. The probe's process reads the attribute
# on the cgroup it runs in, so the value answers for the cgroup that the serve scope gets. It refuses (the caller's
# preflight_fail, exit 2) when the probe does not start, python3 included, and when the value is not 1.
oomd_preflight() {
  local oomd_probe oomd_cgroup oomd_value
  if ! oomd_probe=$(systemd-run --user --scope --quiet -p "MemoryMax=$SERVE_MEMORY_MAX" \
    -p "ManagedOOMPreference=$SERVE_OOM_PREFERENCE" --unit="charliebot-release-trial-serve-probe-$$" \
    python3 -I -c "$OOMD_AVOID_READER" "$CGROUP_ROOT" "$OOMD_AVOID_XATTR"); then
    preflight_fail "the serve scope probe starts and reads $OOMD_AVOID_XATTR on its cgroup"
  fi
  read -r oomd_cgroup oomd_value <<<"$oomd_probe"
  if [[ $oomd_value != 1 ]]; then
    preflight_fail "$OOMD_AVOID_XATTR on the serve scope's cgroup $oomd_cgroup reads '$oomd_value', not 1"
  fi
}
