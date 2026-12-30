#!/usr/bin/env bash
# The comment width check of a review start (dev/improve/review-run.sh): names each comment line of a .rs file that the
# head adds over the Rust width, against the head's merge base with origin/main. rustfmt wraps the code and leaves
# comments as written, so `cargo fmt --check` in CI passes such a line.
#
#   dev/improve/width-check.sh <head revision>
#
# Run in the clone that holds the head. The width is max_width of the head's rust/rustfmt.toml, counted in characters.
# A wide line passes when its trimmed text is among the diff's removed lines (moved code), or when no wrap can shorten
# it to the width: its indent, comment marker and longest word alone exceed it, as with a long URL.
#
# Exit 0: no such line. Exit 1: stderr lists each as `<path>:<line>: <width> columns`. Exit 2: the check cannot
# decide, and stderr names the cause. A usage error exits 2 too.
set -uo pipefail

source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"

cannot() {
  printf 'width check: %s\n' "$*" >&2
  exit 2
}

(( $# == 1 )) || cannot "usage: ${0##*/} <head revision>"
head=$(git rev-parse --verify --quiet "$1^{commit}") || cannot "missing object $1: the head is not in this clone"
config=$(git show "$head:rust/rustfmt.toml" 2>&1) || cannot "cannot read rust/rustfmt.toml of the head: $config"
width=$(sed -n 's/^max_width *= *\([0-9][0-9]*\).*/\1/p' <<<"$config")
[[ $width =~ ^[0-9]+$ ]] || cannot "rust/rustfmt.toml of the head holds no single max_width line"

# The fetch writes only this process's own ref; --refmap= keeps refs/remotes/origin/main where it is.
ref=refs/improve/width-main/$$
trap 'git update-ref -d "$ref"' EXIT
error=$(git_read fetch --quiet --no-tags --no-write-fetch-head --refmap= origin "+refs/heads/main:$ref" 2>&1) \
  || cannot "cannot fetch origin/main: ${error//$'\n'/ }"
base=$(git merge-base "$head" "$ref") || cannot "cannot find the merge base of the head $head and origin/main"

# jq counts characters in every locale.
wide=$(git -c core.quotePath=false diff -U0 --no-renames --no-color --no-ext-diff --no-textconv --text \
  --src-prefix=a/ --dst-prefix=b/ "$base" "$head" | jq -Rrn --argjson width "$width" '
  def trimmed: sub("^\\s+"; "") | sub("\\s+$"; "");
  def unwrappable:
    ((capture("^(?<marker>\\s*(//[/!]?|/\\*[*!]?)\\s*)").marker) as $marker
      | ($marker | length) + ([.[$marker | length:] | splits("\\s+") | length] | max) > $width);
  reduce inputs as $line ({hunk: false, path: "", number: 0, removed: {}, wide: []};
    if $line | startswith("diff --git ") then .hunk = false
    elif $line | startswith("@@ ") then
      .hunk = true | .number = ($line | capture("^@@ [^+]*\\+(?<first>[0-9]+)").first | tonumber)
    elif .hunk | not then
      if $line | startswith("+++ ") then .path = ($line[4:] | sub("\t$"; "") | ltrimstr("b/")) else . end
    elif $line | startswith("-") then .removed[$line[1:] | trimmed] = true
    elif $line | startswith("+") then
      ($line[1:] | sub("\r$"; "")) as $text
      | if (.path | endswith(".rs")) and ($text | trimmed | test("^(//|/\\*)")) and ($text | length) > $width
          and ($text | unwrappable | not)
        then .wide += [{text: ($text | trimmed), at: "\(.path):\(.number): \($text | length) columns"}]
        else . end
      | .number += 1
    else . end)
  | .removed as $removed | .wide[] | select($removed[.text] | not) | .at') \
  || cannot "cannot read the diff of the head $head against $base"
[[ -z $wide ]] && exit 0
printf '%s\n' "$wide" >&2
exit 1
