#!/usr/bin/env bash
# The screenshot gate of an improve round's pull request: the layout of the evidence directory and the merge's
# screenshot check. pr-create runs it before the review, and pr-merge runs the layout check at the merge.
# landing.md (Web page evidence) states the layout; this file enforces it.
#
# This file defines functions and constants. A caller sources it.

source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"

# The first line of a pre-review record, which pr-create writes for its screenshot check before any review has run.
# pr-merge refuses a review record that holds this line (web_evidence_refuse_pre_review). A review's event stream never
# holds it: each line of the stream is an event object, and a tool result carries a file's text inside a JSON string,
# where its quotes are escaped.
WEB_EVIDENCE_PRE_REVIEW_LINE='{"type":"charliebot_pre_review"}'

# web_evidence_body_names <body file>: print the screenshot file names that a body names, one per line, sorted and
# without repeats, as the merge's check reads them: every token that ends in `.png`, by its file name.
web_evidence_body_names() {
  local body=$1
  # A token is a run of ASCII letters, digits, `.`, `_`, `-` and `/`, and a token's trailing dots are shed. grep exits
  # 1 when no token ends in `.png`, which is an empty list; any other grep failure fails the pipeline.
  LC_ALL=C tr -c 'A-Za-z0-9._/-' '\n' <"$body" | sed -e 's/\.*$//' | { grep -E '\.png$' || [[ $? -eq 1 ]]; } \
    | sed -e 's#.*/##' | LC_ALL=C sort -u
}

# web_evidence_top_names <evidence dir>: print the PNG file names at the top level of the evidence directory, one per
# line, sorted. The merge's check reads the top level only.
web_evidence_top_names() {
  local dir=$1
  find "$dir" -mindepth 1 -maxdepth 1 -iname '*.png' -printf '%f\n' | LC_ALL=C sort
}

# web_evidence_layout <evidence dir> <body file> <scratch dir>: print each way the top level of the evidence directory
# differs from the screenshots the body names, and return 1 when it differs. The caller says what it refuses.
web_evidence_layout() {
  local dir=$1 body=$2 scratch=$3 name found=0
  local -a top=() named=()
  local -A at_top=() in_body=()
  web_evidence_body_names "$body" >"$scratch/body-names" || return 1
  web_evidence_top_names "$dir" >"$scratch/top-names" || return 1
  mapfile -t named <"$scratch/body-names"
  mapfile -t top <"$scratch/top-names"
  for name in "${top[@]}"; do at_top[$name]=1; done
  for name in "${named[@]}"; do in_body[$name]=1; done
  for name in "${top[@]}"; do
    [[ -n ${in_body[$name]+x} ]] || {
      printf 'The top level of %s holds %s, which the body does not name; landing.md places each such screenshot in ' \
        "$dir" "$name" >&2
      printf "the evidence directory's extra subfolder.\n" >&2
      found=1
    }
  done
  for name in "${named[@]}"; do
    [[ -n ${at_top[$name]+x} ]] || {
      printf 'The body names %s, which is not a PNG at the top level of %s.\n' "$name" "$dir" >&2
      found=1
    }
  done
  (( found == 0 ))
}

# web_evidence_record <evidence dir> <top names file> <record file>: write the pre-review record that pr-create's
# screenshot check reads. No review has run, so the record opens with WEB_EVIDENCE_PRE_REVIEW_LINE and names a
# successful Read of each PNG the top-names file lists. The check's read rule then holds for a body that
# web_evidence_layout accepted, and its size rules still run on every top-level PNG that no Demo line names. The merge
# checks the review's own record instead.
web_evidence_record() {
  local dir=$1 names=$2 record=$3 name path index=0
  printf '%s\n' "$WEB_EVIDENCE_PRE_REVIEW_LINE" >"$record" || return 1
  while IFS= read -r name; do
    path=${dir}/$name
    path=${path//\\/\\\\}
    path=${path//\"/\\\"}
    printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_%d",' "$index" >>"$record" \
      || return 1
    printf '"name":"Read","input":{"file_path":"%s"}}]}}\n' "$path" >>"$record" || return 1
    printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_%d",' "$index" \
      >>"$record" || return 1
    printf '"is_error":false,"content":"ok"}]}}\n' >>"$record" || return 1
    index=$((index + 1))
  done <"$names"
}

# web_evidence_check <evidence dir> <body file> <changed paths file> <scratch dir> <base rev> <head rev> <confirm>
#   <live sessions record>: pr-create's screenshot gate. A change that alters no web page passes at once, and so does a
# web page change that the confirmation exempts as logging only (`confirm` is 1 when pr-create takes
# --confirm-logging-only-web-change, else 0). A web page change needs an evidence directory whose layout passes
# web_evidence_layout and whose screenshots pass `charliebot screenshots check`, with the pre-review record as the review
# record. The check judges each View line's session by the live sessions record that the last argument names, since the
# improve host has no server. The check compares each listed Rust page source with the merge base of the base and head
# revisions. Each refusal prints its reason and returns 1; nothing was sent.
web_evidence_check() {
  local dir=$1 body=$2 changed=$3 scratch=$4 base=$5 head=$6 confirm=$7 live_sessions=$8 status
  local -a confirm_args=()
  (( confirm == 0 )) || confirm_args=(--confirm-logging-only-web-change)
  # Without an evidence directory the check refuses a web page change with exit 1 and passes any other change with exit
  # 0. Its output names the web page change, and a protected path makes it exit 3: that exit needs screenshots only when
  # the output also names a web page change, as pr-merge's classification reads it.
  set +e
  charliebot screenshots check --pr-body "$body" --base "$base" --head "$head" "${confirm_args[@]}" <"$changed" \
    >"$scratch/classify.out" 2>"$scratch/screenshots.err"
  status=$?
  set -e
  if (( status == 3 )); then
    if grep -q '^web page change: ' "$scratch/classify.out"; then status=1; else status=0; fi
  fi
  if (( status == 0 )); then
    return 0
  fi
  if (( status != 1 )); then
    cat -- "$scratch/screenshots.err" >&2
    printf 'pr-create could not run the screenshot check; nothing was sent.\n' >&2
    return 1
  fi
  [[ -n $dir ]] || {
    printf 'The change alters a web page, so pr-create needs --evidence-dir naming the round evidence directory; ' >&2
    printf 'nothing was sent.\n' >&2
    return 1
  }
  [[ -d $dir ]] || { printf 'The evidence directory is missing: %s; nothing was sent.\n' "$dir" >&2; return 1; }
  web_evidence_layout "$dir" "$body" "$scratch" || {
    printf 'The evidence directory does not match the body; nothing was sent.\n' >&2
    return 1
  }
  web_evidence_record "$dir" "$scratch/top-names" "$scratch/pre-review.ndjson" || return 1
  set +e
  charliebot screenshots check --pr-body "$body" --dir "$dir" --live-sessions "$live_sessions" \
    --review-record "$scratch/pre-review.ndjson" --pre-review --base "$base" --head "$head" \
    "${confirm_args[@]}" <"$changed" \
    >/dev/null 2>"$scratch/screenshots.err"
  status=$?
  set -e
  (( status == 0 )) || {
    cat -- "$scratch/screenshots.err" >&2
    printf 'The round evidence does not pass the screenshot check; nothing was sent.\n' >&2
    return 1
  }
  return 0
}

# web_evidence_merge_read <check output> <check status>: pr-merge's reading of `charliebot screenshots check` without --dir.
# It prints the output's web page line when the change needs screenshots, and returns the exit status that decides the
# merge. A protected path's exit 3 decides by the web page line alone. A logging-only change needs no screenshot, View
# line or layout check, so it prints no web page line and returns 0.
web_evidence_merge_read() {
  local output=$1 status=$2 web
  web=$(grep -E '^web page change: ' <<< "$output" || true)
  if grep -qE '^logging-only web page change: ' <<< "$output"; then
    web=''
  fi
  if (( status == 3 )); then
    if [[ -n $web ]]; then status=1; else status=0; fi
  fi
  printf '%s' "$web"
  return "$status"
}

# web_evidence_fetch_main <ref>: fetch origin's main into <ref>, a ref that this process owns, so that pr-merge's
# screenshot check compares each listed Rust page source with the current main rather than the clone's copy of it. The
# caller deletes the ref when it exits. A failed fetch prints its cause and returns 2.
web_evidence_fetch_main() {
  local ref=$1 error
  if ! error=$(git_read fetch --quiet --no-tags --no-write-fetch-head origin "+refs/heads/main:$ref" 2>&1); then
    printf 'cannot fetch origin/main for the screenshot check: %s\n' "${error//$'\n'/ }" >&2
    return 2
  fi
}

# web_evidence_refuse_pre_review <review record>: pr-merge's refusal of a pre-review record. It prints a refusal and
# returns 1 when the record holds WEB_EVIDENCE_PRE_REVIEW_LINE, returns 0 when it does not, and returns 2 with a message
# when the record cannot be read.
web_evidence_refuse_pre_review() {
  local record=$1 status=0
  grep -qxF -e "$WEB_EVIDENCE_PRE_REVIEW_LINE" -- "$record" || status=$?
  case $status in
    0)
      printf 'Refused pr-merge: %s is a pre-review record that pr-create wrote, not a review; nothing was merged.\n' \
        "$record" >&2
      return 1
      ;;
    1) return 0 ;;
    *)
      printf 'Cannot read the review record %s; nothing was merged.\n' "$record" >&2
      return 2
      ;;
  esac
}

# web_evidence_review_backend <facts dir>: print the registered backend type of the review that wrote --review-record,
# from <facts dir>/review/option.json (the launch directory inside a round, or the evidence directory outside one).
# The improve host holds no host configuration, so the screenshot check reads the record in that backend type's format.
web_evidence_review_backend() {
  local option="$1/review/option.json"
  [[ -r $option ]] || {
    printf 'Refused pr-merge: the review launch record %s is missing; nothing was merged.\n' "$option" >&2
    return 2
  }
  jq -er '.option.id' "$option" >/dev/null || {
    printf 'Refused pr-merge: %s names no review backend id; nothing was merged.\n' "$option" >&2
    return 2
  }
  jq -er '.option.type' "$option" || {
    printf 'Refused pr-merge: %s names no review backend type; nothing was merged.\n' "$option" >&2
    return 2
  }
}

# web_evidence_run_check <evidence dir> <changed paths file> <check_args...>: run `charliebot` with `check_args` and the
# changed paths on its stdin, pointing CODEX_HOME at the kept Codex review directory when present so a Codex review's
# ImageView reads are found both inside and outside a round. The exit status is the check's own. The paths come from the
# file, not from a pipe: a pipe's writer fails when the check exits before it reads, and pipefail then reports that
# failure as the check's status 1, which pr-merge reads as a web page change.
web_evidence_run_check() {
  local evidence_dir=$1 changed=$2
  shift 2
  if [[ -n $evidence_dir && -d $evidence_dir/review-codex ]]; then
    CODEX_HOME="$evidence_dir/review-codex" charliebot "$@" <"$changed"
  else
    charliebot "$@" <"$changed"
  fi
}
