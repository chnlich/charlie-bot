#!/usr/bin/env bash
# The agent-kill kernel rule's build, install, check and remove, one subcommand each:
#
#   build [--output PATH]   compile agent_kill.bpf.c into agent_kill.o; run it on a build host through
#                           dev/remote-run/run.sh, pinned to a host of the install host's architecture. Needs
#                           bpftool and the kernel's BTF at /sys/kernel/btf/vmlinux. Without clang or the libbpf
#                           headers it fetches both packages with apt-get download, without root; the fetched
#                           clang uses the host's LLVM libraries.
#   install OBJECT          root: install OBJECT, the load helper and the boot unit, then enable and load the
#                           rule. Safe to repeat.
#   check                   from inside an agent session: prove the rule by effect — SIGCONT to a throwaway
#                           process outside the session is refused with EPERM, one inside the session succeeds,
#                           and kill -0 on the outside process still passes.
#   remove                  root: disable the unit and remove it, the helper, the object and the bpffs pins.
#                           Safe to repeat.
#
# charliebot-agent-kill.service loads the rule at boot before the user managers start. The server reports once
# at start when the unit is installed but the rule is not active.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
readonly HERE
readonly SOURCE=$HERE/agent_kill.bpf.c
readonly HELPER_SOURCE=$HERE/charliebot-agent-kill-load

readonly OBJECT_DIR=/usr/local/lib/charliebot-agent-kill
readonly OBJECT_PATH=$OBJECT_DIR/agent_kill.o
readonly UNIT_PATH=/etc/systemd/system/charliebot-agent-kill.service
readonly HELPER_PATH=/usr/local/sbin/charliebot-agent-kill-load
readonly PIN_DIR=/sys/fs/bpf/charliebot-agent-kill
readonly UNIT_NAME=charliebot-agent-kill.service

die() {
  echo "agent-kill: $*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
usage: agent-kill.sh build [--output PATH]
       agent-kill.sh install OBJECT      (root)
       agent-kill.sh check               (from inside an agent session)
       agent-kill.sh remove              (root)
EOF
}

# bpftool_path prints the first usable bpftool: the running kernel's tools directory, PATH, the common
# locations, then any linux-tools-* directory.
bpftool_path() {
  local candidate found
  candidate="/usr/lib/linux-tools-$(uname -r)/bpftool"
  [ -x "$candidate" ] && { printf '%s\n' "$candidate"; return 0; }
  found=$(command -v bpftool 2>/dev/null || true)
  [ -n "$found" ] && { printf '%s\n' "$found"; return 0; }
  for candidate in /usr/lib/linux-tools/bpftool /usr/sbin/bpftool /usr/bin/bpftool /sbin/bpftool /bin/bpftool; do
    [ -x "$candidate" ] && { printf '%s\n' "$candidate"; return 0; }
  done
  for candidate in /usr/lib/linux-tools-*/bpftool; do
    [ -x "$candidate" ] && { printf '%s\n' "$candidate"; return 0; }
  done
  return 1
}

cmd_build() {
  local output=$HERE/agent_kill.o
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --output) output=${2:?--output needs a path}; shift 2 ;;
      -h|--help) usage; return 0 ;;
      *) die "build: unknown argument $1" ;;
    esac
  done
  [[ -f $SOURCE ]] || die "build: no rule source at $SOURCE"
  local bpftool
  bpftool=$(bpftool_path) || die "build: no bpftool found; install linux-tools or bpftool on the build host"
  [[ -r /sys/kernel/btf/vmlinux ]] ||
    die "build: /sys/kernel/btf/vmlinux is not readable; the build host's kernel needs BTF (CONFIG_DEBUG_INFO_BTF)"
  local work vmlinux_h
  work=$(mktemp -d)
  trap 'rm -rf "$work"' RETURN
  vmlinux_h=$work/vmlinux.h
  "$bpftool" btf dump file /sys/kernel/btf/vmlinux format c >"$vmlinux_h" ||
    die "build: $bpftool could not dump the kernel BTF"
  local clang include=()
  if ! clang=$(command -v clang) || [[ ! -f /usr/include/bpf/bpf_helpers.h ]]; then
    (
      cd "$work"
      apt-get download -q clang-18 libbpf-dev
      for package in ./*.deb; do dpkg -x "$package" root; done
    ) || die "build: clang or the libbpf headers are missing, and apt-get download of clang-18 libbpf-dev failed"
    clang=$work/root/usr/lib/llvm-18/bin/clang
    include=(-idirafter "$work/root/usr/include")
  fi
  # __TARGET_ARCH_* names the architecture of the host that runs this build, not of the install host.
  local arch
  case $(uname -m) in
    x86_64 | amd64) arch=x86 ;;
    aarch64 | arm64) arch=arm64 ;;
    *) die "build: unsupported architecture $(uname -m)" ;;
  esac
  "$clang" -g -O2 -target bpf "-D__TARGET_ARCH_$arch" -I"$work" "${include[@]}" -c "$SOURCE" -o "$output" ||
    die "build: $clang failed"
  echo "build: wrote $output with $bpftool"
}

cmd_install() {
  [[ $# == 1 ]] || die "install: usage: agent-kill.sh install OBJECT"
  local object=$1
  [[ $EUID == 0 ]] || die "install: run as root, e.g. sudo $0 install $object"
  [[ -f $object ]] || die "install: no such object: $object"
  install -D -m 644 "$object" "$OBJECT_PATH"
  install -m 755 "$HELPER_SOURCE" "$HELPER_PATH"
  # The unit is a system unit, so it is written here rather than kept as a file under scripts/systemd/: the
  # *.service glob of install-slice-units.sh installs every such file into the user manager.
  cat >"$UNIT_PATH" <<'EOF'
[Unit]
Description=CharlieBot agent sessions may signal only their own session's processes
# The rule must be loaded before any user manager starts: the first session cgroup exists only after
# user@<uid>.service runs, and systemd-user-sessions.service orders before every user manager.
After=sysinit.target
Before=systemd-user-sessions.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/charliebot-agent-kill-load
ExecStop=/usr/bin/rm -rf /sys/fs/bpf/charliebot-agent-kill
# A oneshot unit has no start timeout by default, and every user login waits for this unit. A hung loader is
# killed and the unit fails; the two timeouts add up when the loader ignores SIGTERM.
TimeoutStartSec=10
TimeoutStopSec=10

[Install]
WantedBy=multi-user.target
EOF
  chmod 644 "$UNIT_PATH"
  systemctl daemon-reload
  systemctl enable "$UNIT_NAME" >/dev/null
  # restart, not start: a repeat install reloads the program from the new object. A failed load is reported by
  # the readback below, with the unit's journal named.
  systemctl restart "$UNIT_NAME" || true
  local state enabled
  state=$(systemctl is-active "$UNIT_NAME" 2>&1 || true)
  enabled=$(systemctl is-enabled "$UNIT_NAME" 2>&1 || true)
  echo "install: wrote $OBJECT_PATH, $HELPER_PATH, $UNIT_PATH"
  echo "install: $UNIT_NAME is $state, $enabled at boot"
  if [[ $state != active ]]; then
    echo "install: the rule did not load; see journalctl -u $UNIT_NAME -b" >&2
    return 1
  fi
}

cmd_remove() {
  [[ $EUID == 0 ]] || die "remove: run as root, e.g. sudo $0 remove"
  systemctl disable --now "$UNIT_NAME" >/dev/null 2>&1 || true
  rm -f "$UNIT_PATH" "$HELPER_PATH"
  rm -rf "$OBJECT_DIR" "$PIN_DIR"
  systemctl daemon-reload
  echo "remove: $UNIT_NAME, $HELPER_PATH and $OBJECT_DIR are gone"
}

cmd_check() {
  # The sender of every kill below is this script, so the check is meaningful only from inside the agents
  # slice. Outside it the rule cannot refuse, and the outside kill would pass for the wrong reason.
  [[ -r /proc/self/cgroup ]] || die "check: /proc/self/cgroup is not readable"
  grep -qE '(^|/)charliebot-agents\.slice(/|$)' /proc/self/cgroup ||
    die "check: this process is not inside charliebot-agents.slice; run it from an agent session"
  export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
  [[ -d $XDG_RUNTIME_DIR ]] ||
    die "check: no user runtime directory at $XDG_RUNTIME_DIR; the outside process needs systemd-run --user"
  command -v systemd-run >/dev/null 2>&1 ||
    die "check: systemd-run is not on PATH; the outside process needs the user manager"

  local unit="charliebot-kill-check-out-$$" outside= inside= rc err failed=0
  # A transient service of the user manager places the throwaway outside the agents slice and returns at once,
  # so the check holds no child whose wait could hang. Its main pid is read back once systemd has started it.
  systemd-run --user --collect -q --unit="$unit" sleep 300 ||
    die "check: systemd-run could not start the outside throwaway process"
  for _ in $(seq 1 50); do
    outside=$(systemctl --user show "$unit.service" -p MainPID --value 2>/dev/null || true)
    [[ $outside =~ ^[1-9][0-9]*$ ]] && break
    sleep 0.1
  done
  if [[ ! $outside =~ ^[1-9][0-9]*$ ]]; then
    echo "check: FAIL the outside throwaway process did not start" >&2
    systemctl --user stop "$unit.service" >/dev/null 2>&1 || true
    return 1
  fi

  sleep 300 &
  inside=$!

  # kill -0 must pass: signal 0 never reaches the rule's refusal.
  if kill -0 "$outside" 2>/dev/null; then
    echo "check: PASS kill -0 on the outside process"
  else
    echo "check: FAIL kill -0 on the outside process was refused" >&2
    failed=1
  fi

  err=$(kill -CONT "$outside" 2>&1) && rc=0 || rc=$?
  if (( rc != 0 )) && [[ $err == *permitted* ]]; then
    echo "check: PASS SIGCONT to the outside process refused (EPERM)"
  else
    echo "check: FAIL SIGCONT to the outside process was not refused (rc=$rc: $err)" >&2
    failed=1
  fi

  if kill -CONT "$inside" 2>/dev/null; then
    echo "check: PASS SIGCONT to the inside process"
  else
    echo "check: FAIL SIGCONT to the inside process was refused" >&2
    failed=1
  fi

  kill "$inside" 2>/dev/null || true
  wait "$inside" 2>/dev/null || true
  systemctl --user stop "$unit.service" >/dev/null 2>&1 || true
  return "$failed"
}

case ${1:-} in
  build) shift; cmd_build "$@" ;;
  install) shift; cmd_install "$@" ;;
  check) shift; cmd_check "$@" ;;
  remove) shift; cmd_remove "$@" ;;
  -h|--help) usage; exit 0 ;;
  '') usage; exit 0 ;;
  *) usage >&2; exit 1 ;;
esac
