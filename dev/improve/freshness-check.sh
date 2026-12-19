#!/usr/bin/env bash
# The conditional freshness check of an improve round's landing protocol (dev/improve/landing.md Step 6). It reads
# origin/main into a ref of its own process, never moving the clone's refs, and decides whether the round's rebase
# onto origin/main may be skipped: the rebase is needed only when main moved into a path the head changes, into a
# shared build or test path, or into a change that conflicts with the head.
#
#   dev/improve/freshness-check.sh [head revision]
#
# Exit 0: the freshness rebase may be skipped; the head already contains origin/main, or main's new commits change
# no path the head changes, no shared build or test path, and merge cleanly.
# Exit 1: the freshness rebase is required; stderr names the main commit and path, the shared path and its class,
# or each conflict.
# Exit 2: the check cannot safely decide; stderr names the cause. A failed fetch, revision read, merge-base read,
# path-list read or merge dry run lands here, so no uncertain read skips the rebase. A usage error exits 2 too.
set -uo pipefail

source "$(dirname -- "${BASH_SOURCE[0]}")/main-movement.sh"

if (( $# > 1 )); then
  printf 'usage: %s [head revision]\n' "$0" >&2
  exit 2
fi
if (( $# == 0 )); then
  check_freshness_rebase_needed
else
  check_freshness_rebase_needed "$1"
fi
