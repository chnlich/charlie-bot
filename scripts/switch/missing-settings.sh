#!/usr/bin/env bash
# The release report of the settings this host lacks, sourced by switch-server.sh. `switch-helper missing-settings`
# (rust/crates/app/cli/src/commands/switch_helper/missing_settings.rs) holds the rules. The preflight reads the list
# once and logs it, and each final verdict logs it again. The list refuses nothing: a failed read is logged in its
# place. It reads the switch's globals (HELPER_BIN, TARGET_HOME, REPO_ROOT, OLD_SHA, TARGET_SHA). scripts/release-follow.sh
# repeats the lines by their `missing settings: ` prefix.

MISSING_SETTINGS=""

# read_missing_settings: reads and logs the list. A back run reads nothing: its forward switch holds the report.
read_missing_settings() {
  [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ] || return 0
  local rc
  MISSING_SETTINGS="$(timeout 60 "$HELPER_BIN" switch-helper missing-settings "$TARGET_HOME" "$REPO_ROOT" \
    "$OLD_SHA" "$TARGET_SHA" 2>&1)"
  rc=$?
  [ "$rc" -eq 0 ] || MISSING_SETTINGS="the read failed (exit $rc), the switch goes on: ${MISSING_SETTINGS//$'\n'/; }"
  log_missing_settings
}

# log_missing_settings: the list in the switch log; nothing before the list is read.
log_missing_settings() {
  [ -n "$MISSING_SETTINGS" ] || return 0
  local line
  while IFS= read -r line; do
    log "missing settings: $line"
  done <<<"$MISSING_SETTINGS"
}
