#!/usr/bin/env bash
# The release lab's one-host pin. Sourced by the lab's caller entries; this file defines functions only.

# release_lab_require_pinned_host: the measurement, its artifacts and its key copy belong to one build host. The
# explicit alias is required because the caller stages the key there by ssh, and failover off keeps every remote-run
# call on that same host. The runner's --pick-host read validates the alias against remote_run.hosts; with the alias
# set it makes no ssh call.
release_lab_require_pinned_host() {
  case ${ENABLE_BUILD_HOST_FAILOVER:-1} in
    0 | false) ;;
    *)
      printf 'release-lab: set ENABLE_BUILD_HOST_FAILOVER=0 and REMOTE_RUN_BUILD_HOST to a listed build host\n' >&2
      return 2
      ;;
  esac
  if [[ -z ${REMOTE_RUN_BUILD_HOST:-} ]]; then
    printf 'release-lab: REMOTE_RUN_BUILD_HOST is unset; name a listed build host\n' >&2
    return 2
  fi
  local runner
  runner=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../remote-run" && pwd -P)/run.sh
  "$runner" --pick-host > /dev/null
}
