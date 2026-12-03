#!/usr/bin/env bash
# The poor-network run citation: the check that a pull request's `Poor-network run:` line names a run whose result files
# the round's evidence directory holds, and that those files record the commit the line names.
#
# A pull request cites a poor-network bench figure on one line for each side of the run that produced it:
#
#   Poor-network run: <run id> <before or after> <full commit sha>
#
# A poor-network run is one run directory that dev/poor-network/run.sh writes. Its result files sit in the round's
# evidence directory under extra/poor-network-rows/<run id>/. The cited side's JSON, <side>.json, records the commit:
# the before side's `commit` is the commit it measured. The after side's `commit` is a tree label, so the check accepts
# `harnessCommit` only when that label's tree matches `harnessTree`. A stored-reference after side records a base-plus-
# change label, not a commit for its measured tree, so the check refuses it.
#
# This file defines functions only. side-record.sh's body check calls poor_network_run_check_line for each such line.

# poor_network_run_check_line <evidence dir> <line>: pass when the line names a run side whose JSON is in the evidence
# directory and records the line's commit. A refusal names the line.
poor_network_run_check_line() {
  local dir=$1 line=$2 run side commit file recorded
  if [[ ! $line =~ ^Poor-network\ run:\ ([0-9]{8}T[0-9]{6}Z)\ (before|after)\ ([0-9a-f]{40})$ ]]; then
    printf 'poor-network run check: "%s" is not the accepted citation form, %s\n' "$line" \
      '"Poor-network run: <run id> <before or after> <full commit sha>".' >&2
    return 1
  fi
  run=${BASH_REMATCH[1]} side=${BASH_REMATCH[2]} commit=${BASH_REMATCH[3]}
  file="$dir/extra/poor-network-rows/$run/$side.json"
  if [[ ! -f $file ]]; then
    printf 'poor-network run check: "%s" cites run files that are absent from the evidence directory: %s\n' \
      "$line" "$file" >&2
    return 1
  fi
  recorded=$(node -e '
    const [file, side] = process.argv.slice(1);
    const record = JSON.parse(require("node:fs").readFileSync(file, "utf8"));
    let value = record.commit;
    if (side === "after") {
      const tree = /^tree ([0-9a-f]{40})$/.exec(record.commit ?? "");
      value = tree?.[1] === record.harnessTree ? record.harnessCommit : "";
    }
    process.stdout.write(typeof value === "string" ? value : "");
  ' "$file" "$side") || {
    printf 'poor-network run check: "%s" cites %s, which is not readable JSON\n' "$line" "$file" >&2
    return 1
  }
  if [[ ! $recorded =~ ^[0-9a-f]{40}$ ]]; then
    printf 'poor-network run check: "%s" cites %s, which does not record a full measured commit for the %s side\n' \
      "$line" "$file" "$side" >&2
    return 1
  fi
  if [[ $recorded != "$commit" ]]; then
    printf 'poor-network run check: "%s" names commit %s, but %s records %s\n' \
      "$line" "$commit" "$file" "${recorded:-none}" >&2
    return 1
  fi
  return 0
}
