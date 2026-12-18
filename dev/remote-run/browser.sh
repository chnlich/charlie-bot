#!/usr/bin/env bash
# The Chrome variables of a build host's command: the browser that each one names, as the build host sees it.
#
# Sourced by run.sh, which passes both functions to remote_run_remote_command (common.sh). The build host gets none of the
# caller's environment, so each variable reaches the command in one of two ways:
# - a variable the caller set travels by value, an empty value included, as an assignment before the exec;
# - CHARLIEBOT_TEST_CHROME_BIN, when the caller left it unset, is resolved on the build host: the newest Playwright
#   Chromium under the host's home. A host with none gets no value, and the web tests stop at their first browser launch
#   and name the variable. The snap Chromium is never a candidate: its DevTools pipe resets under the web tests.

# Prints the assignments for the Chrome variables that the caller set, each followed by a space.
remote_run_browser_assignments() {
  local assignments=''
  if [[ -n ${IMPROVE_BROWSER+x} ]]; then
    assignments+=$(printf 'IMPROVE_BROWSER=%q ' "$IMPROVE_BROWSER")
  fi
  if [[ -n ${POOR_NETWORK_CHROME+x} ]]; then
    assignments+=$(printf 'POOR_NETWORK_CHROME=%q ' "$POOR_NETWORK_CHROME")
  fi
  if [[ -n ${CHARLIEBOT_TEST_CHROME_BIN+x} ]]; then
    assignments+=$(printf 'CHARLIEBOT_TEST_CHROME_BIN=%q ' "$CHARLIEBOT_TEST_CHROME_BIN")
  fi
  printf '%s' "$assignments"
}

# Prints the remote shell statements that export CHARLIEBOT_TEST_CHROME_BIN as the newest executable Playwright
# Chromium on the build host. The glob matches each Playwright layout (chrome-linux, chrome-linux64, chrome-linux-arm64)
# and skips the headless shell's directories. Prints nothing when the caller set the variable: its value travels as an
# assignment instead.
remote_run_browser_prelude() {
  if [[ -n ${CHARLIEBOT_TEST_CHROME_BIN+x} ]]; then
    return 0
  fi
  printf '%s' 'c=$(for f in "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux*/chrome; do [ -x "$f" ] && printf "%s\n" "$f"; done | sort -V | tail -n 1); if [ -n "$c" ]; then export CHARLIEBOT_TEST_CHROME_BIN="$c"; fi; '
}
