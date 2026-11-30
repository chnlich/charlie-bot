# The side CLI check of a serve trial: the charliebot beside a side's server binary must carry the
# serve-on-free-port verb, which start_server calls to bind the trial's port and start the server. A side built
# before that verb existed has no such verb, so the trial refuses the side in its preflight, before any server
# starts. The refusal names the verb and the side's commit, the record that dev/improve/side-binary.sh writes as
# <binary>.source-commit. This file defines functions only.

# side_cli_check CLI BINARY: pass when the release-helper usage of CLI lists serve-on-free-port. Otherwise print the
# FAIL and CAUSE lines and return 1. The usage comes from `release-helper --help`, which the caller has already run.
side_cli_check() {
  local cli=$1 binary=$2 usage commit
  usage=$("$cli" release-helper --help)
  if grep -q '^  serve-on-free-port ' <<<"$usage"; then
    return 0
  fi
  if ! IFS= read -r commit <"$binary.source-commit"; then
    commit="not recorded ($binary.source-commit cannot be read)"
  fi
  printf 'FAIL serve SideCli: the side predates serve-on-free-port: %s has no such verb in release-helper\n' "$cli"
  printf 'CAUSE serve: the side was built from commit %s; a side needs a build from a commit that has %s\n' \
    "$commit" serve-on-free-port
  return 1
}
