//! Private helpers and the stub scripts behind the public surface. Nothing here is re-exported from lib.rs.

use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

pub(crate) const SYSTEMCTL: &str = r#"case "$*" in
  *charliebot-agents.slice*)
    echo "ActiveState=${SYSTEMCTL_ACTIVE_STATE:-active}"
    echo "MemoryMax=${SYSTEMCTL_MEMORY_MAX:-{memory_max}}"
    echo "MemorySwapMax=${SYSTEMCTL_MEMORY_SWAP_MAX:-{memory_swap_max}}"
    echo "CPUWeight=${SYSTEMCTL_CPU_WEIGHT:-{cpu_weight}}"
    echo "IOWeight=${SYSTEMCTL_IO_WEIGHT:-{io_weight}}"
    ;;
  *)
    exit 1
    ;;
esac
"#;

// The systemd-run stub's stand-in for systemd's expansion of a service's command line, for its ${...} forms, as systemd
// 255 applies them: a ${...} whose text holds a colon stays as it is, a ${NAME} gives the value of NAME (nothing when
// NAME is unset), and any other ${...} gives nothing. The stub leaves out the braceless forms systemd also expands, a
// whole-word $NAME and $$; the switch's launcher holds neither.
pub(crate) const SYSTEMD_RUN: &str = r#"expand_braced() {
  local text=$1 body
  expanded=""
  while [[ $text == *'${'*'}'* ]]; do
    expanded+=${text%%'${'*}
    text=${text#*'${'}
    body=${text%%\}*}
    text=${text#*\}}
    if [[ $body == *:* ]]; then
      expanded+='${'$body'}'
    elif [[ $body =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
      expanded+=${!body}
    fi
  done
  expanded+=$text
}
arguments=("$@")
separator=-1
for index in "${!arguments[@]}"; do
  if [ "${arguments[index]}" = "--" ]; then
    separator=$index
    break
  fi
done
unit_name=""
for argument in "$@"; do
  case "$argument" in
    --unit=*) unit_name=${argument#--unit=} ;;
  esac
done
# The refusal applies to the launcher's scope starts. A switch unit is not one of them.
case "$unit_name" in
  charliebot-switch-*) ;;
  *)
    if [ "${SYSTEMD_RUN_REFUSE_ALL:-0}" = "1" ]; then
      echo "stub systemd-run: start refused by test" >&2
      exit 1
    fi
    ;;
esac
records="${BASH_SOURCE[0]%/*}/systemd-run.records"
if [ -f "$records" ] && cut -f1 "$records" | grep -Fxq -- "$unit_name"; then
  echo "Failed to start transient scope unit: Unit $unit_name.scope was already loaded or has a fragment file." >&2
  exit 1
fi
printf '%s' "$unit_name" >> "$records"
for argument in "$@"; do
  printf '\t%s' "$argument" >> "$records"
done
printf '\n' >> "$records"
# A service expands its command line as systemd does, and a scope does not; --expand-environment=no turns it off.
scope=0
expand=1
for argument in "$@"; do
  case "$argument" in
    --scope) scope=1 ;;
    --expand-environment=no) expand=0 ;;
  esac
done
if [ "$scope" = 0 ] && [ "$expand" = 1 ]; then
  for index in "${!arguments[@]}"; do
    if [ "$index" -gt "$separator" ]; then
      expand_braced "${arguments[index]}"
      arguments[index]=$expanded
    fi
  done
fi
case "$unit_name" in
  # A switch unit runs outside the caller's process group, as a unit of the user manager does. The setsid exec keeps
  # this pid, so the file names the switch process for a test that waits for it to end.
  charliebot-switch-*)
    echo "$$" > "${BASH_SOURCE[0]%/*}/switch-unit.pid"
    exec setsid -w "${arguments[@]:separator+1}"
    ;;
esac
# With a file named systemd-run.detach beside this stub, a server scope's command outlives its parent: the stub exits
# and leaves the command to the nearest subreaper, in the launcher's process group and on its terminal. The test that
# writes the file makes itself that subreaper.
if [[ $unit_name == charliebot-server-* && -f ${BASH_SOURCE[0]%/*}/systemd-run.detach ]]; then
  "${arguments[@]:separator+1}" &
  exit 0
fi
exec "${arguments[@]:separator+1}"
"#;

pub(crate) fn read_text(reader: &mut impl Read) -> String {
  let mut bytes = Vec::new();
  reader.read_to_end(&mut bytes).expect("read the command's output");
  String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
  // A command that a signal ended reports 128 plus the signal number, as a shell does.
  status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// One setting's value from a unit file: the last assignment wins, as it does in systemd.
pub(crate) fn unit_setting<'a>(text: &'a str, key: &str) -> Option<&'a str> {
  let prefix = format!("{key}=");
  text.lines().filter_map(|line| line.strip_prefix(prefix.as_str())).next_back()
}
