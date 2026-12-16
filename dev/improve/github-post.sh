#!/usr/bin/env bash
# The single entry point for a round's text-carrying GitHub writes.
#
# Every pull-request title, body, comment, commit message and branch name that a
# round sends goes through here. The script first scans the text for the exact
# value of each credential the round holds, then with the leak rules
# (dev/check-skills-host-leak.sh), and sends nothing on a hit. A leak-rule hit
# is rewritten by the caller and resubmitted. A credential hit stops the round:
# the scanner names the kind, and nothing is rewritten.
#
# The push subcommand checks the pushed text in-process before calling git push — names, commits, diffs,
# decompressed blobs and docs — and the pre-push hook of the clone (dev/git-hooks/pre-push) applies the same
# checks inside git push, so a clone without the hooks path is still covered.
#
# Every gh call names its repository. A call that takes --repo gets the round's repository (github-repo.sh) unless the
# call names one, and gh api names it in the endpoint path, so no call reads the repository from the working directory.
# The repository is the round's repository fact: the launch directory's in a round, the evidence copy in a merge outside
# one.
#
# Calls that carry no round-written text stay bare gh: gh api -X PUT
# "repos/<owner>/<repo>/pulls/<PR>/update-branch", gh run rerun, and the read-only calls.
# The gh shim checks their arguments. gh 2.45 has no gh pr update-branch command,
# so branch updates use the REST endpoint. A merge goes through pr-merge, which
# refuses a draft pull request, a diff a live claim newly conflicts with (dev/improve/claim-check.sh), a web page change
# whose evidence directory fails the screenshot check, whose body lacks a View line, or whose View value is not the
# path and query, starting with `/`, of a page on the CharlieBot server (`charliebot screenshots check` and
# `live_sessions_check` judge it), and carries the View lines (`View:` or `View (not-found):`) into the squash commit
# message. A web page change whose View line names a session that the round's live sessions record does not judge as
# its marker says is refused too (dev/improve/live-sessions.sh).
# pr-merge also runs the main-movement gate (dev/improve/main-movement.sh) on every call before any wait, and again
# right before the merge request: it refuses a merge when origin/main holds a commit that the head lacks and that
# changes a file the pull request changes, with exit 77 and nothing merged.
# For a web page change, the review record (--review-record: the round's last review's events.ndjson, which review-run.sh
# keeps as review-events.ndjson in the round's evidence directory) must show a read of each screenshot the body names.
# The check reads that record in the format of the review backend that the round's launch record names
# (review/option.json). A pre-review record that pr-create wrote for its own check is refused, and a web page change's
# evidence layout is checked again (dev/improve/web-evidence.sh). It also refuses a merge unless the newest verdict
# comment names the pull request's head sha and reports no issues. pr-comment --verdict-head writes that comment: its
# first line names
# the head the review read, and the call refuses any head that is not the pull request's full head sha as GitHub
# reads it now, before it posts.
# Inside a round, pr-merge refuses every merge while the round's switch is off (round-merge.sh): the refusal names
# merge-outside-round-fresh.sh as the merge path and sends nothing, so the pull request stays open for that merge.
# pr-merge also refuses a merge whose round event log or review record reads a skill file outside the round's skills
# directory; dev/improve/skill-reads.sh names each such path. Inside a round (IMPROVE_LAUNCH_DIR is set) the round's
# facts are the live launch directory and IMPROVE_SKILLS_DIR. A merge outside a round takes them from the evidence
# directory that --evidence-dir names, where the round kept its copies (see round_facts and merge_facts). Outside a
# round the entry points are dev/improve/github-post-outside-round.sh (every verb but pr-merge) and
# dev/improve/merge-outside-round.sh (pr-merge); each checks the round host's items before this script runs. A pr-create
# outside a round takes its claims from the claim directory that create-outside-round-fresh.sh built (see below).
# After the merge, pr-merge reads the pull request back from GitHub and prints its number, reviewed head, merge commit
# and state; a readback that does not show the merge at the reviewed head exits 4. A merge that GitHub refuses, or whose
# head moved while it waited, reads back too and exits 1 with its State line. Inside a round the whole merge runs as a
# holder job that keeps the landing-queue entry (merge-turn.sh).
#
# pr-edit does not call gh pr edit: on gh 2.45 that fails on the Projects
# (classic) lookup. It reads the PR's URL with gh pr view, then sends the
# checked title and body with gh api -X PATCH on the REST pull endpoint.
#
# pr-create runs the screenshot gate before the review (dev/improve/web-evidence.sh). A change that alters no web page
# passes. A web page change must pass the evidence layout and the merge's screenshot check, so a fault stops the round
# before the review instead of at the merge. landing.md (Web page evidence) states the layout.
#
# pr-create and pr-merge check the citations of the body (dev/improve/side-record.sh): a line that contains
# `Side record:` or `Poor-network run:` outside its accepted form is refused. The cited side records and poor-network
# runs are checked against the round's evidence directory when they receive --evidence-dir, and a body that cites
# either without it is refused. pr-create catches a bad citation before the pull request exists. pr-merge runs the check
# on the body as it will merge, so an edit made after creation is checked too; pr-edit does not check.
#
# pr-create of the code-style direction (IMPROVE_DIRECTION=code_style) refuses a body whose rule lines do not quote the
# cited lines of the pinned Google style guide in the kit's dev/improve/google-styleguide/, and a body with no rule
# line (dev/improve/code-style-rules.sh). Other directions' pr-create takes no such check.
#
# pr-create and pr-merge also refuse a diff that a claim in the round's in-flight list, inflight-files.txt, newly
# conflicts with: the launch directory's inside a round. Outside one, pr-create and pr-merge read the claim directory
# that --claims-dir names, built at call time (fresh-claims.sh). The evidence directory's list is the round's record,
# and no claim check reads it. The test is one function, check_inflight_claims in dev/improve/claim-check.sh, which the
# Step 3 check runs too. A claim that the list marks
# absent-on-origin-main does not refuse while origin/main has no object at its path; once origin/main has the path, the
# marker is stale and the claim is judged like any other. The pull request's own head branch claims nothing for itself.
# A refusal names each claimed path with its claimant and the cause, and sends nothing; each claim that passes is named
# on stderr.
#
# pr-create also refuses a diff that deletes or renames a path which the head's tree still names outside recorded
# data, or names a recorded line that the body does not name as <path>:<line> (dev/improve/moved-references.sh). A
# refusal names each line and sends nothing. pr-merge does not repeat this check.
#
# usage:
#   github-post.sh pr-create --title <title> --body-file <file> [--evidence-dir <dir>] [--claims-dir <dir>] [--draft]
#     [gh pr create args...]
#   github-post.sh pr-comment --body-file <file> [--verdict-head <sha>] <PR> [gh pr comment args...]
#   github-post.sh pr-close --comment-file <file> <PR> [--delete-branch] [gh pr close args...]
#   github-post.sh pr-edit [--title <title>] [--body-file <file>] [--repo <owner/repo>] <PR>
#   github-post.sh pr-merge [--evidence-dir <dir>] [--claims-dir <dir>] [--review-record <file>]
#                           <PR> [--repo <owner/repo>]
#   github-post.sh push [git push args...]
#
# Exit codes: 0 sent, 1 leak hit (nothing sent), 2 setup refusal (nothing sent),
# 3 credential hit (nothing sent; the round stops), 4 a merge was sent without a matching MERGED readback, or a
# different merged head was read back.
# pr-merge exits 1 when GitHub refuses the merge, the head moves during the wait, or the landing queue's wait fails, and
# no matching merge is read back. A head whose checks fail in a way main lacks, or do not settle within the bound, is
# refused before any queue entry or turn, and the reason names each failure with its run link. pr-merge
# reports GitHub's state.
# Its exit 75 means the landing queue's turn did not come
# within the bound; no merge was sent, the result includes GitHub's state readback, and the queue's stderr says whether
# it removed the entry. Its exit 76 means a round's holder job still waits and keeps the entry:
# nothing merged yet, and the caller reruns the same pr-merge (merge-turn.sh; landing.md, Step 7).
# Its exit 77 means origin/main holds a commit that the reviewed head lacks and that changes a file the pull request
# changes (main-movement.sh): nothing merged, and the round rebases the pull request onto origin/main and gets a new
# review.
set -euo pipefail

usage() {
  sed -n '/^# usage:/,/^# Exit codes:/p' "$0" >&2
}

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
scanner="$repo_root/dev/check-skills-host-leak.sh"
source "$repo_root/dev/push-text-lists.sh"
source "$repo_root/dev/improve/side-record.sh"
source "$repo_root/dev/improve/web-evidence.sh"
source "$repo_root/dev/improve/code-style-rules.sh"
source "$repo_root/dev/improve/moved-references.sh"
source "$repo_root/dev/improve/live-sessions.sh"
source "$repo_root/dev/improve/claim-check.sh"
source "$repo_root/dev/improve/kit-skills.sh"
source "$repo_root/dev/improve/github-repo.sh"
source "$repo_root/dev/improve/round-merge.sh"
source "$repo_root/dev/improve/merge-turn.sh"
source "$repo_root/dev/improve/main-movement.sh"
source "$repo_root/dev/improve/pr-open.sh"

tmp_dir=$(mktemp -d)
# The one exit trap, on every exit path: it removes the temp directory, which holds the credential values, deletes the
# origin/main ref that pr-merge fetches for its screenshot check (served_base_ref), and then releases pr-merge's
# landing-queue entry and turn when the call holds them (holds_queue_refs, set in pr-merge). A holder job writes its
# result last, after the release (merge-turn.sh).
holds_queue_refs=0
served_base_ref=
on_exit() {
  local exit_status=$?
  rm -rf "$tmp_dir"
  if [[ -n $served_base_ref ]]; then
    git update-ref -d "$served_base_ref" || printf 'cannot remove the ref %s\n' "$served_base_ref" >&2
  fi
  if [[ $holds_queue_refs -eq 1 ]]; then
    charliebot land queue release --pr "$pr_number" --owner "$owner" || {
      printf 'PR %s: releasing the landing queue entry or turn failed; its heartbeat expires in 180 s.\n' \
        "$pr_selector" >&2
    }
    holds_queue_refs=0
  fi
  merge_turn_finish "$exit_status"
}
trap on_exit EXIT

# The local pattern file must hold a pattern before any text leaves: missing, unreadable or empty outside
# comments is a refusal, not a silent pass, so nothing goes out with its host rules silently dropped.
tmp_patterns="$tmp_dir/patterns"
: > "$tmp_patterns"
source "$repo_root/dev/leak-patterns.sh"
load_host_patterns --require
export EXTRA_PATTERNS_FILE="$extra_patterns_file"

# The credential values of this process, read once: a setup refusal (exit 2) sends nothing.
credential_values="$tmp_dir/credential-values"
"$scanner" --credential-values > "$credential_values" || exit 2

# check_text <field> <file>: scan the file as one text, first for the credential values, then with the leak rules.
# Each scanner run writes its output to the check log. The log reaches stderr only when the check refuses: a credential
# hit names its kind there, a leak-rule hit its matched lines. A passing check prints nothing, so stdout carries the
# subcommand's own result alone.
check_text() {
  local field=$1 file=$2 status
  local log="$tmp_dir/check.log"
  set +e
  "$scanner" --credential-check "$credential_values" "$field" < "$file" > "$log"
  status=$?
  set -e
  if [[ "$status" -eq 3 ]]; then
    cat -- "$log" >&2
    printf 'credential check hit in %s; nothing was sent. The round stops here: the kind named above is the reason.\n' \
      "$field" >&2
    exit 3
  fi
  [[ "$status" -eq 0 ]] || { cat -- "$log" >&2; exit "$status"; }
  set +e
  "$scanner" --require-local-patterns --stdin < "$file" > "$log"
  status=$?
  set -e
  if [[ "$status" -eq 0 ]]; then
    return 0
  fi
  cat -- "$log" >&2
  if [[ "$status" -eq 1 ]]; then
    printf 'host-leak check hit in %s; nothing was sent\n' "$field" >&2
    exit 1
  fi
  exit "$status"
}

check_string() {  # check_string <field> <text>
  local field=$1 text=$2
  printf '%s\n' "$text" > "$tmp_dir/field"
  check_text "$field" "$tmp_dir/field"
}

require_readable() {  # require_readable <path> <what>
  if [[ ! -r "$1" ]]; then
    printf 'Cannot read %s file: %s\n' "$2" "$1" >&2
    exit 2
  fi
}

# without_round_dirs: set gh_args to the call's arguments without each --evidence-dir and --claims-dir option, which
# this script reads.
without_round_dirs() {
  local skip_next=0 arg
  gh_args=()
  for arg in "${orig_args[@]}"; do
    if [[ $skip_next -eq 1 ]]; then
      skip_next=0
      continue
    fi
    case "$arg" in
      --evidence-dir|--claims-dir) skip_next=1 ;;
      --evidence-dir=*|--claims-dir=*) ;;
      *) gh_args+=("$arg") ;;
    esac
  done
}

# refuse_without_pr <verb>: exit 2 with the usage block, because the call names no pull request. gh pr view with --repo
# cannot infer a pull request from the current branch, so a call without its number would fail inside gh. Nothing is
# sent.
refuse_without_pr() {
  printf 'Refused %s without a PR number: name the pull request by its number or URL; nothing was sent.\n' "$1" >&2
  usage
  exit 2
}

# take_pr_selector <verb>: set pr_selector to the call's one positional argument, the pull request it names. A call
# that names none, or two, or an empty one (an unset variable's expansion), sends nothing.
take_pr_selector() {
  [[ ${#positional_args[@]} -ge 1 ]] || refuse_without_pr "$1"
  [[ ${#positional_args[@]} -eq 1 ]] || {
    printf 'Refused a second PR selector: %s takes one; nothing was sent.\n' "$1" >&2
    exit 2
  }
  [[ -n "${positional_args[0]}" ]] || { printf 'Refused an empty PR selector; nothing was sent.\n' >&2; exit 2; }
  pr_selector=${positional_args[0]}
}

# check_verdict_head <head> <selector> <repo>: exit 2 unless <head> is the full 40-character sha that GitHub reads as
# the head of the pull request <selector> names in <repo>. An empty or short head, or the sha of an older commit, sends
# nothing. The refusal names the given head and the pull request's head.
check_verdict_head() {
  local head=$1 selector=$2 repo=$3 pr_head
  pr_head=$(gh pr view "$selector" --repo "$repo" --json headRefOid --jq .headRefOid) || {
    printf 'Cannot read the head of PR %s; nothing was sent.\n' "$selector" >&2
    exit 2
  }
  if [[ ! "$head" =~ ^[0-9a-f]{40}$ || "$head" != "$pr_head" ]]; then
    printf 'Refused --verdict-head "%s": the head of PR %s is %s, and a verdict names that full 40-character sha; ' \
      "$head" "$selector" "$pr_head" >&2
    printf 'nothing was sent.\n' >&2
    exit 2
  fi
}

# round_facts <verb>: set facts_dir, the directory of the round's facts that a call reads: the repository fact and the
# live sessions record. Inside a round it is the live launch directory. Outside one it is the evidence directory that
# --evidence-dir names, which holds the round's record of the in-flight list (landing.md, Step 7). The claims of a
# pr-create or pr-merge outside a round come from --claims-dir instead (the pr-create branch and merge_facts). A missing
# item stops the call and names it. This runs before any call to GitHub, so nothing is sent.
round_facts() {
  local verb=$1
  if [[ -n ${IMPROVE_LAUNCH_DIR-} ]]; then
    facts_dir=$IMPROVE_LAUNCH_DIR
    return 0
  fi
  [[ -n $evidence_dir ]] || {
    printf 'Refused %s outside a round: --evidence-dir must name the round evidence directory; nothing was sent.\n' \
      "$verb" >&2
    exit 2
  }
  [[ -r "$evidence_dir/inflight-files.txt" ]] || {
    printf 'Refused %s outside a round: the evidence directory lacks %s; nothing was sent.\n' \
      "$verb" "$evidence_dir/inflight-files.txt" >&2
    exit 2
  }
  facts_dir=$evidence_dir
}

# merge_facts: set skills_dir, the skills tree that pr-merge's skill check reads, and facts_dir through round_facts.
# Inside a round the skills are IMPROVE_SKILLS_DIR. Outside a round the event log and the kit revision come from the
# evidence directory too, and the kit revision names the skills tree that the round host's runner checkout holds
# (kit-skills.sh). Each missing fact, or a missing skills tree, stops the merge and names it. This runs before any call
# to GitHub.
merge_facts() {
  local fact revision
  round_facts pr-merge
  if [[ -n ${IMPROVE_LAUNCH_DIR-} ]]; then
    [[ -n ${IMPROVE_SKILLS_DIR-} ]] || {
      printf 'Refused pr-merge: IMPROVE_LAUNCH_DIR and IMPROVE_SKILLS_DIR name the round; nothing was merged.\n' >&2
      exit 2
    }
    skills_dir=$IMPROVE_SKILLS_DIR
    return 0
  fi
  for fact in round-events.ndjson kit-revision repository; do
    [[ -r "$evidence_dir/$fact" ]] || {
      printf 'Refused pr-merge outside a round: the evidence directory lacks %s; nothing was merged.\n' \
        "$evidence_dir/$fact" >&2
      exit 2
    }
  done
  revision=$(<"$evidence_dir/kit-revision")
  [[ $revision =~ ^[0-9a-f]{40}$ ]] || {
    printf 'Refused pr-merge: %s does not hold a full kit revision; nothing was merged.\n' \
      "$evidence_dir/kit-revision" >&2
    exit 2
  }
  skills_dir=$(kit_skills_dir "$revision") || {
    printf 'Refused pr-merge: the runner checkout holds no skills tree for kit revision %s; nothing was merged.\n' \
      "$revision" >&2
    exit 2
  }
}

[[ $# -ge 1 ]] || { usage; exit 2; }
subcommand=$1
shift
orig_args=("$@")
title='' body_file='' comment_file='' verdict_head='' verdict_requested=0 evidence_dir='' confirm_logging_only=0
# claims_dir: the claim directory that --claims-dir names. pr-create and pr-merge outside a round read the list in it.
claims_dir=''
# explicit_repo: the --repo a call names, which gh receives unchanged; repository: the round's, resolved on first use.
explicit_repo='' repository=''
# positional_args: the call's arguments that are not flags, in order. A verb that names a pull request takes its number
# or URL from here (take_pr_selector).
positional_args=()
# facts_dir: the directory of the round's facts, which holds the repository fact. merge_facts names the evidence
# directory of a merge outside a round.
facts_dir=${IMPROVE_LAUNCH_DIR-}

# Text reaches gh only through the checked fields. An inline text argument would
# go to gh unchecked, so it is refused before any call; its value is not echoed.
while [[ $# -gt 0 ]]; do
  case "$1" in
    --title|-t) title=$2; shift 2 ;;
    --body-file|-F) body_file=$2; shift 2 ;;
    --comment-file) comment_file=$2; shift 2 ;;
    --repo|-R)
      [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused %s without a repo value.\n' "$1" >&2; exit 2; }
      explicit_repo=$2
      shift 2
      ;;
    --repo=*)
      explicit_repo=${1#--repo=}
      [[ -n "$explicit_repo" ]] || { printf 'Refused --repo without a repo value.\n' >&2; exit 2; }
      shift
      ;;
    --verdict-head)
      [[ $# -ge 2 ]] || { printf 'Refused --verdict-head without a head value; nothing was sent.\n' >&2; exit 2; }
      verdict_requested=1
      verdict_head=$2
      shift 2
      ;;
    --evidence-dir)
      [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --evidence-dir without a directory.\n' >&2; exit 2; }
      evidence_dir=$2
      shift 2
      ;;
    --evidence-dir=*)
      evidence_dir=${1#--evidence-dir=}
      [[ -n "$evidence_dir" ]] || { printf 'Refused --evidence-dir without a directory.\n' >&2; exit 2; }
      shift
      ;;
    --claims-dir) [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --claims-dir without a directory.\n' >&2; exit 2; }
      claims_dir=$2; shift 2 ;;
    --claims-dir=*) claims_dir=${1#--claims-dir=}; shift ;;
    --confirm-logging-only-web-change) confirm_logging_only=1; shift ;;
    --body|-b|--comment|-c|--title=*|--body=*|--body-file=*|--comment-file=*|--comment=*|-[btcF]?*)
      printf 'Refused an inline text argument; pass text with --title, --body-file or --comment-file.\n' >&2
      exit 2
      ;;
    -*) shift ;;
    *) positional_args+=("$1"); shift ;;
  esac
done
[[ -z $claims_dir || $subcommand == pr-create || $subcommand == pr-merge ]] \
  || { printf 'Refused --claims-dir: %s takes none; nothing was sent.\n' "$subcommand" >&2; exit 2; }

case "$subcommand" in
  pr-create)
    [[ -n "$title" && -n "$body_file" ]] || { usage; exit 2; }
    require_readable "$body_file" body
    check_string title "$title"
    check_text body "$body_file"
    # The code-style direction names each rule it applies from the kit's pinned copy of its guide.
    if [[ ${IMPROVE_DIRECTION-} == code_style ]]; then
      code_style_check_body "$body_file" || exit 2
    fi
    # A draft waits for its measurements, so it may cite no record yet; its cited records still pass the check.
    # The head is the branch the call names. Without --head, gh takes the current branch, and so does this check.
    draft=0
    pr_head=$(git branch --show-current) || {
      printf 'Cannot read the current branch for the claim check; nothing was sent.\n' >&2
      exit 2
    }
    set -- "${orig_args[@]}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --draft|-d)
          draft=1
          shift
          ;;
        --head|-H)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused %s without a branch.\n' "$1" >&2; exit 2; }
          pr_head=$2
          shift 2
          ;;
        --head=*)
          pr_head=${1#--head=}
          [[ -n "$pr_head" ]] || { printf 'Refused --head without a branch.\n' >&2; exit 2; }
          shift
          ;;
        *) shift ;;
      esac
    done
    side_record_check_body "$evidence_dir" "$body_file" "$draft" || exit 2
    # The claim check reads the diff the pull request will show: its head against origin/main, the round's base.
    git diff --name-only --no-renames "origin/main...$pr_head" > "$tmp_dir/changed" || {
      printf 'Cannot read the changed paths of %s for the claim check; nothing was sent.\n' "$pr_head" >&2
      exit 2
    }
    round_facts pr-create
    # The claim check reads the list in the claim directory: outside a round, --claims-dir names the directory that
    # create-outside-round-fresh.sh built at call time; inside a round, the launch directory holds the list.
    if [[ -n ${IMPROVE_LAUNCH_DIR-} && -n $claims_dir ]]; then
      printf 'Refused --claims-dir inside a round; nothing was sent.\n' >&2; exit 2
    elif [[ -z ${IMPROVE_LAUNCH_DIR-} && -z $claims_dir ]]; then
      printf 'Refused pr-create outside a round without --claims-dir; nothing was sent.\n' >&2; exit 2
    fi
    check_inflight_claims "$tmp_dir/changed" "$pr_head" "$pr_head" "${claims_dir:-$facts_dir}/inflight-files.txt" || {
      if [[ $? -eq 3 ]]; then
        printf 'nothing was sent.\n' >&2
      else
        printf 'PR changes a path that a live claim holds and does not merge clean with; nothing was sent.\n' >&2
      fi
      exit 2
    }
    moved_references_check "$tmp_dir" "$pr_head" "$body_file" || exit 2
    # The pull request's base is origin/main, the base that the claim check's diff above reads. The View sessions are
    # checked against the launch record before the screenshot check, the order pr-merge uses, so a session that the
    # record refuses is named by the record.
    live_sessions_check "$body_file" "$facts_dir/live-sessions.tsv" "$tmp_dir/changed" origin/main "$pr_head" \
      "$confirm_logging_only" || {
      printf 'nothing was sent.\n' >&2
      exit 2
    }
    web_evidence_check "$evidence_dir" "$body_file" "$tmp_dir/changed" "$tmp_dir" origin/main "$pr_head" \
      "$confirm_logging_only" "$facts_dir/live-sessions.tsv" || exit 2
    without_round_dirs
    if [[ -z $explicit_repo ]]; then
      repository=$(round_repository "$subcommand" "$facts_dir") || exit 2
      gh_args+=(--repo "$repository")
    fi
    gh pr create "${gh_args[@]}"
    ;;
  pr-comment)
    take_pr_selector pr-comment
    [[ -n "$body_file" ]] || { usage; exit 2; }
    [[ -n $explicit_repo ]] || repository=$(round_repository "$subcommand" "$facts_dir") || exit 2
    require_readable "$body_file" body
    # A verdict comment opens with the full head sha its review read: pr-merge reads that first line back.
    if [[ $verdict_requested -eq 1 ]]; then
      check_verdict_head "$verdict_head" "$pr_selector" "${explicit_repo:-$repository}"
      { printf 'Review verdict on %s\n\n' "$verdict_head"; cat -- "$body_file"; } > "$tmp_dir/verdict-body"
      body_file=$tmp_dir/verdict-body
    fi
    check_text body "$body_file"
    # gh receives the checked file, so the body it posts is the text that passed; the flags that name the
    # body and the verdict head are removed from the arguments first.
    gh_args=()
    skip_next=0
    for arg in "${orig_args[@]}"; do
      if [[ $skip_next -eq 1 ]]; then
        skip_next=0
        continue
      fi
      case "$arg" in
        --verdict-head|--body-file|-F) skip_next=1 ;;
        *) gh_args+=("$arg") ;;
      esac
    done
    [[ -n $explicit_repo ]] || gh_args+=(--repo "$repository")
    gh pr comment "${gh_args[@]}" --body-file "$body_file"
    ;;
  pr-close)
    take_pr_selector pr-close
    [[ -n "$comment_file" ]] || { usage; exit 2; }
    [[ -n $explicit_repo ]] || repository=$(round_repository "$subcommand" "$facts_dir") || exit 2
    require_readable "$comment_file" comment
    check_text body "$comment_file"
    gh_args=()
    skip_next=0
    for arg in "${orig_args[@]}"; do
      if [[ $skip_next -eq 1 ]]; then
        skip_next=0
        continue
      fi
      if [[ "$arg" == --comment-file ]]; then
        skip_next=1
        continue
      fi
      gh_args+=("$arg")
    done
    [[ -n $explicit_repo ]] || gh_args+=(--repo "$repository")
    gh pr close "${gh_args[@]}" --comment "$(cat "$comment_file")"
    ;;
  pr-edit)
    [[ -n "$title" || -n "$body_file" ]] || { usage; exit 2; }
    # The PATCH sends only the title and body, and takes its PR from the selector and --repo.
    # Any other argument would be dropped unsent, so it is refused by name before any check or call.
    pr_selector='' pr_repo=''
    set -- "${orig_args[@]}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --title|-t|--body-file|-F) shift 2 ;;
        --repo|-R)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused %s without a repo value.\n' "$1" >&2; exit 2; }
          pr_repo=$2
          shift 2
          ;;
        --repo=*)
          pr_repo=${1#--repo=}
          [[ -n "$pr_repo" ]] || { printf 'Refused --repo without a repo value.\n' >&2; exit 2; }
          shift
          ;;
        -*)
          printf 'Refused %s: pr-edit sends only --title, --body-file, --repo and a PR selector.\n' "${1%%=*}" >&2
          exit 2
          ;;
        *)
          [[ -n "$1" ]] || { printf 'Refused an empty PR selector.\n' >&2; exit 2; }
          [[ -z "$pr_selector" ]] || { printf 'Refused a second PR selector: pr-edit takes one.\n' >&2; exit 2; }
          pr_selector=$1
          shift
          ;;
      esac
    done
    [[ -n "$pr_selector" ]] || refuse_without_pr pr-edit
    [[ -z "$title" ]] || check_string title "$title"
    [[ -z "$body_file" ]] || { require_readable "$body_file" body; check_text body "$body_file"; }
    # gh pr view resolves the PR from the selector and --repo that gh pr edit took. Its URL carries the owner, repo and
    # number for the REST call.
    [[ -n "$pr_repo" ]] || pr_repo=$(round_repository "$subcommand" "$facts_dir") || exit 2
    pr_url=$(gh pr view "$pr_selector" --repo "$pr_repo" --json url --jq .url)
    [[ "$pr_url" =~ ^https://[^/]+/([^/]+)/([^/]+)/pull/([0-9]+)$ ]] || {
      printf 'Cannot read the owner, repo and number from the PR URL gh printed: %s\n' "$pr_url" >&2
      exit 2
    }
    patch_args=(api -X PATCH "repos/${BASH_REMATCH[1]}/${BASH_REMATCH[2]}/pulls/${BASH_REMATCH[3]}")
    [[ -z "$title" ]] || patch_args+=(-f "title=$title")
    [[ -z "$body_file" ]] || patch_args+=(-F "body=@$body_file")
    gh "${patch_args[@]}" > /dev/null
    printf '%s\n' "$pr_url"
    ;;
  pr-merge)
    # Inside a round, a merge with the round-merge switch off is refused before any call to GitHub (round-merge.sh).
    round_merge_refuse
    # The round's merge. A web page change passes the screenshot check of
    # `charliebot screenshots check`, which reads the changed paths on stdin and the base and head revisions of the
    # pull request. Its pull request body must carry a View line whose value is the path and query, starting with `/`,
    # of a page on the CharlieBot server. The check prints a `web page change:` line exactly when the change alters a
    # web page, so this script keeps no second copy of the rule. The check also reads the review record, which must
    # show a read of each screenshot the body names. The View lines go into the squash
    # commit message as trailers, which the release switch reads back to capture
    # the live page.
    evidence_dir='' claims_dir='' review_record='' review_backend='' pr_selector='' pr_repo='' merge_hold_dir=''
    set -- "${orig_args[@]}"
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --merge-hold-dir)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --merge-hold-dir without a directory.\n' >&2; exit 2; }
          merge_hold_dir=$2
          shift 2
          ;;
        --evidence-dir)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --evidence-dir without a directory.\n' >&2; exit 2; }
          evidence_dir=$2
          shift 2
          ;;
        --evidence-dir=*)
          evidence_dir=${1#--evidence-dir=}
          [[ -n "$evidence_dir" ]] || { printf 'Refused --evidence-dir without a directory.\n' >&2; exit 2; }
          shift
          ;;
        --review-record)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --review-record without a file.\n' >&2; exit 2; }
          review_record=$2
          shift 2
          ;;
        --review-record=*)
          review_record=${1#--review-record=}
          [[ -n "$review_record" ]] || { printf 'Refused --review-record without a file.\n' >&2; exit 2; }
          shift
          ;;
        --confirm-logging-only-web-change) shift ;;
        --claims-dir)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused --claims-dir without a directory.\n' >&2; exit 2; }
          claims_dir=$2
          shift 2
          ;;
        --repo|-R)
          [[ $# -ge 2 && -n "$2" ]] || { printf 'Refused %s without a repo value.\n' "$1" >&2; exit 2; }
          pr_repo=$2
          shift 2
          ;;
        --repo=*)
          pr_repo=${1#--repo=}
          [[ -n "$pr_repo" ]] || { printf 'Refused --repo without a repo value.\n' >&2; exit 2; }
          shift
          ;;
        -*)
          printf 'Refused %s: pr-merge takes %s.\n' "${1%%=*}" \
            '--evidence-dir, --claims-dir, --review-record, --repo and one PR selector' >&2
          exit 2
          ;;
        *)
          [[ -n "$1" ]] || { printf 'Refused an empty PR selector.\n' >&2; exit 2; }
          [[ -z "$pr_selector" ]] || { printf 'Refused a second PR selector: pr-merge takes one.\n' >&2; exit 2; }
          pr_selector=$1
          shift
          ;;
      esac
    done
    [[ -n "$pr_selector" ]] || { usage; exit 2; }
    merge_facts
    # The claim check reads the list in the claim directory: outside a round, --claims-dir names the directory that
    # merge-outside-round.sh built at merge time, and inside a round the launch directory holds the list.
    if [[ -n ${IMPROVE_LAUNCH_DIR-} && -n $claims_dir ]]; then
      printf 'Refused --claims-dir inside a round; nothing was merged.\n' >&2; exit 2
    elif [[ -z ${IMPROVE_LAUNCH_DIR-} && -z $claims_dir ]]; then
      printf 'Refused pr-merge outside a round without --claims-dir; nothing was merged.\n' >&2; exit 2
    fi
    claim_list=${claims_dir:-$facts_dir}/inflight-files.txt
    [[ -n "$pr_repo" ]] || pr_repo=$(round_repository "$subcommand" "$facts_dir") || exit 2
    repo_args=(--repo "$pr_repo")
    # A draft waits for its measurements, so this check stays ahead of every read and merge of the pull request, and
    # ahead of the queue wait: a draft is refused before its call takes a turn.
    draft_state=$(gh pr view "$pr_selector" "${repo_args[@]}" --json isDraft --jq .isDraft) || {
      printf 'Cannot read the draft state of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    case "$draft_state" in
      false) ;;
      true)
        printf 'PR %s is a draft: a draft waits for its measurements; nothing was merged.\n' "$pr_selector" >&2
        exit 2
        ;;
      *)
        printf 'Cannot read the draft state of PR %s; nothing was merged.\n' "$pr_selector" >&2
        exit 2
        ;;
    esac
    # The head and the changed paths are read before any wait, because the main-movement gate runs on every call: a
    # rerun after exit 76 refuses here, and a live holder of the pull request stops (main-movement.sh). The changed
    # paths come from the pull request's files endpoint, one page at a time. `gh pr diff` asks GitHub for the whole
    # diff in one request, and GitHub answers HTTP 422 ("The diff is taking too long to generate") for a large one. A
    # renamed file names its old path too, so a main commit that changes the old path is a change to a file the pull
    # request changes.
    # gh api takes the host of a HOST/OWNER/REPO name; an OWNER/REPO name uses gh's default host, as gh pr view does.
    merge_head=$(gh pr view "$pr_selector" "${repo_args[@]}" --json headRefOid --jq .headRefOid) || {
      printf 'Cannot read the head of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    pr_number=$(gh pr view "$pr_selector" "${repo_args[@]}" --json number --jq .number) || {
      printf 'Cannot read the number of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    if [[ $pr_repo == */*/* ]]; then
      files_host=(--hostname "${pr_repo%%/*}")
      files_path=${pr_repo#*/}
    else
      files_host=()
      files_path=$pr_repo
    fi
    changed=$(gh api "${files_host[@]}" --paginate "repos/$files_path/pulls/$pr_number/files" \
      --jq '.[] | .filename, (.previous_filename // empty)') || {
      printf 'Cannot read the changed paths of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    printf '%s\n' "$changed" > "$tmp_dir/changed"
    main_movement_gate "$pr_selector" "$merge_head" "$tmp_dir/changed"
    # Inside a round the merge runs as a holder job that keeps the queue entry; this call waits for its result
    # (merge-turn.sh). The holder itself carries on below.
    if [[ -n ${IMPROVE_LAUNCH_DIR-} && -z $merge_hold_dir ]]; then
      merge_turn_foreground "$pr_selector" "$repo_root/dev/improve/github-post.sh" "${orig_args[@]}"
    fi
    # The merge head carries a clean verdict: the newest verdict comment names the head sha and reports no issues.
    # A verdict on an older head, or one that reports findings, refuses the merge.
    gh pr view "$pr_selector" "${repo_args[@]}" --json comments \
      --jq '[.comments[] | select(.body | startswith("Review verdict on "))] | last | .body // ""' \
      > "$tmp_dir/verdict" || {
      printf 'Cannot read the comments of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    verdict_named=$(sed -n '1s/^Review verdict on //p' "$tmp_dir/verdict")
    if [[ -z "$verdict_named" ]]; then
      printf 'PR %s has no review verdict comment; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    fi
    if [[ "$verdict_named" != "$merge_head" ]]; then
      printf 'PR %s: its newest review verdict names %s, not the head %s; nothing was merged.\n' \
        "$pr_selector" "$verdict_named" "$merge_head" >&2
      exit 2
    fi
    if ! grep -qxF 'Code review: no issues found.' "$tmp_dir/verdict" ||
      grep -qE '^- .*\(confidence [0-9]+\)' "$tmp_dir/verdict"; then
      printf 'PR %s: the review verdict on head %s reports findings; nothing was merged.\n' \
        "$pr_selector" "$merge_head" >&2
      exit 2
    fi
    # The body is read once: the citation check and the View lines below both use this copy, which is the
    # text the squash commit carries.
    gh pr view "$pr_selector" "${repo_args[@]}" --json body --jq .body > "$tmp_dir/pr-body" || {
      printf 'Cannot read the body of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    side_record_check_body "$evidence_dir" "$tmp_dir/pr-body" 0 || {
      printf 'PR %s does not pass the citation check; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    pr_head=$(gh pr view "$pr_selector" "${repo_args[@]}" --json headRefName --jq .headRefName) || {
      printf 'Cannot read the head branch of PR %s; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    check_inflight_claims "$tmp_dir/changed" "$pr_head" "$merge_head" "$claim_list" || {
      if [[ $? -eq 3 ]]; then
        printf 'PR %s: nothing was merged.\n' "$pr_selector" >&2
      else
        printf 'PR %s changes a path that a live claim holds and does not merge clean with; nothing was merged.\n' \
          "$pr_selector" >&2
      fi
      exit 2
    }
    # The session View lines are checked against the round's launch record, as pr-create checked them before it sent.
    # The screenshot decision compares each listed Rust page source with the merge base of the current origin/main and
    # the reviewed head. The changed paths come from the pull request, so the base must be the current main: it is
    # fetched into a ref that on_exit deletes, and the clone's remote-tracking origin/main is not moved.
    served_base_ref="refs/improve/served-base/$$"
    web_evidence_fetch_main "$served_base_ref" || {
      printf 'PR %s: nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    live_sessions_check "$tmp_dir/pr-body" "$facts_dir/live-sessions.tsv" "$tmp_dir/changed" \
      "$served_base_ref" "$merge_head" "$confirm_logging_only" || {
      printf 'PR %s: nothing was merged.\n' "$pr_selector" >&2
      exit 2
    }
    # pr-create's pre-review record passes the screenshot check's read rule with no review behind it, so a merge refuses
    # it and needs the review's own record.
    if [[ -n "$review_record" ]]; then
      web_evidence_refuse_pre_review "$review_record" || exit 2
      review_backend=$(web_evidence_review_backend "$facts_dir") || exit 2
    fi
    # `charliebot` is the round's own build (dev/improve/remote-runner.sh builds it), so it carries
    # the window sizes this check reads.
    check_args=(screenshots check --pr-body "$tmp_dir/pr-body" --base "$served_base_ref" --head "$merge_head")
    # The round's View sessions are judged by its live sessions record: the improve host has no server to ask.
    [[ -z "$evidence_dir" ]] || check_args+=(--dir "$evidence_dir" --live-sessions "$facts_dir/live-sessions.tsv")
    [[ -z "$review_record" ]] || check_args+=(--review-record "$review_record" --review-backend "$review_backend")
    (( confirm_logging_only == 0 )) || check_args+=(--confirm-logging-only-web-change)
    set +e
    check_output=$(web_evidence_run_check "$evidence_dir" "$tmp_dir/changed" "${check_args[@]}")
    check_status=$?
    web_change=$(web_evidence_merge_read "$check_output" "$check_status")
    check_status=$?
    set -e
    if [[ "$check_status" -ne 0 ]]; then
      if [[ -z "$evidence_dir" ]]; then
        printf 'PR %s changes a web page, so pr-merge needs --evidence-dir naming the round evidence directory; nothing was merged.\n' \
          "$pr_selector" >&2
      else
        printf 'PR %s did not pass the screenshot check; nothing was merged.\n' "$pr_selector" >&2
      fi
      exit 2
    fi
    # The merge sends this body, so the layout is checked here too: pr-edit can change the body after pr-create.
    if [[ -n "$web_change" ]] && ! web_evidence_layout "$evidence_dir" "$tmp_dir/pr-body" "$tmp_dir"; then
      printf 'PR %s: the evidence directory does not match its body; nothing was merged.\n' "$pr_selector" >&2
      exit 2
    fi
    # A round reads each skill file from its skills directory. The round's event log and the review record must hold no
    # skill read from any other copy; the check names each path it refuses.
    skill_logs=("$facts_dir/round-events.ndjson")
    [[ -z "$review_record" ]] || skill_logs+=("$review_record")
    skill_status=0
    "$repo_root/dev/improve/skill-reads.sh" "$skills_dir" "${skill_logs[@]}" || skill_status=$?
    if [[ "$skill_status" -ne 0 ]]; then
      printf 'PR %s: the skill check of the round refused its event logs (status %s, named above);' \
        "$pr_selector" "$skill_status" >&2
      printf ' nothing was merged.\n' >&2
      exit 2
    fi
    # The merge head carries the screenshots status once every check has passed; the agent's gh gate reads it.
    gh api "${files_host[@]}" --method POST "repos/$files_path/statuses/$merge_head" -f state=success \
      -f context=charliebot/screenshots -f description=checked >/dev/null || {
      printf 'PR %s: cannot write the screenshots status on %s; nothing was merged.\n' "$pr_selector" "$merge_head" >&2
      exit 2
    }
    merge_args=(pr merge --squash "$pr_selector" --match-head-commit "$merge_head" "${repo_args[@]}")
    if [[ -n "$web_change" ]]; then
      pr_title=$(gh pr view "$pr_selector" "${repo_args[@]}" --json title --jq .title) || {
        printf 'Cannot read the title of PR %s; nothing was merged.\n' "$pr_selector" >&2
        exit 2
      }
      sed -n -E 's/^(View( \(not-found\))?:)[[:space:]]*(.*[^[:space:]]|)[[:space:]]*$/\1 \3/p' "$tmp_dir/pr-body" \
        > "$tmp_dir/views"
      if [[ ! -s "$tmp_dir/views" ]]; then
        printf 'PR %s changes a web page, so its body must carry a `View: <path and query>` line naming the path and query, starting with `/`, of the page that opens the changed state; nothing was merged.\n' \
          "$pr_selector" >&2
        exit 2
      fi
      # The View lines move to the message's end, so the squash commit carries each exactly once, as a trailer
      # block; a duplicate line would capture the live page twice at the release switch.
      {
        sed -E '/^View( \(not-found\))?:/d' "$tmp_dir/pr-body"
        printf '\n'
        cat "$tmp_dir/views"
      } > "$tmp_dir/merge-body"
      check_string title "$pr_title"
      check_text body "$tmp_dir/merge-body"
      merge_args+=(--subject "$pr_title" --body-file "$tmp_dir/merge-body")
    fi
    # Every merge into the base branch holds the landing queue's turn. The queue verbs live in the `charliebot` on
    # PATH, so this script refuses when that binary predates them: a round script and the binary it calls must come
    # from the same release.
    if [[ -z ${CHARLIEBOT_LAND_TURN-} ]]; then
      for verb in acquire release; do
        charliebot land queue "$verb" --help >/dev/null 2>&1 || {
          printf 'Refused pr-merge: the charliebot binary on PATH has no `land queue %s` verb; this host must run the release that ships it; nothing was merged.\n' \
            "$verb" >&2
          exit 2
        }
      done
      pr_number=$(gh pr view "$pr_selector" "${repo_args[@]}" --json number --jq .number) || {
        printf 'Cannot read the number of PR %s; nothing was merged.\n' "$pr_selector" >&2
        exit 2
      }
      [[ $pr_number =~ ^[0-9]+$ ]] || {
        printf 'Cannot read the number of PR %s; nothing was merged.\n' "$pr_selector" >&2
        exit 2
      }
      # The merge takes the landing queue's turn in the foreground, inside and outside a round alike, so no server and no
      # wake are needed. A round's owner is its launch id. Outside a round each call names its own owner, so two calls
      # never share an entry or a turn.
      if [[ -n ${IMPROVE_LAUNCH_DIR-} ]]; then
        owner=$(basename -- "$IMPROVE_LAUNCH_DIR")
        [[ -n $owner ]] || {
          printf 'Refused pr-merge: IMPROVE_LAUNCH_DIR names no launch id; nothing was merged.\n' >&2
          exit 2
        }
      else
        owner="outside-round-$pr_number-$(date -u +%Y%m%dT%H%M%SZ)-$$"
      fi
      # The exit trap (on_exit) releases the entry and the turn on every exit, a signal that cuts the wait included: a
      # cut call must leave no stale entry behind it, waiting out the 180 s heartbeat expiry in the queue's order.
      holds_queue_refs=1
      trap 'exit 130' INT
      trap 'exit 143' TERM
      acquire_status=0
      merge_turn_acquire "$pr_number" "$owner" "$merge_head" "$pr_repo" "$(merge_turn_bound)" || acquire_status=$?
      if [[ $acquire_status -eq 75 ]]; then
        # The verb removed the entry at the bound, so the exit trap has nothing to release.
        holds_queue_refs=0
        readback=$(merge_turn_readback "$pr_selector" "$pr_repo") || {
          printf 'PR %s: the queue bound was reached and GitHub readback failed; no merge was sent.\n' \
            "$pr_selector" >&2
          exit 75
        }
        IFS=$'\t' read -r merged_number merged_state merged_head merge_commit <<< "$readback"
        merge_turn_report "$merged_number" "$merge_head" "$merged_state" "$merged_head" "$merge_commit"
        if [[ $merged_state == MERGED ]]; then
          if [[ $merged_head == "$merge_head" && -n $merge_commit ]]; then
            exit 0
          fi
          printf 'PR %s: GitHub reads MERGED at head %s with merge commit %s; the reviewed-head merge is not confirmed.\n' \
            "$pr_selector" "$merged_head" "${merge_commit:-none}" >&2
          exit 4
        fi
        if [[ -n $merged_head && $merged_head != "$merge_head" ]]; then
          printf 'PR %s: its head moved to %s while it waited; no merge was sent.\n' \
            "$pr_selector" "$merged_head" >&2
          exit 1
        fi
        printf 'PR %s: the landing queue bound was reached; no merge was sent. ' \
          "$pr_selector" >&2
        printf 'GitHub reads state %s at head %s.\n' "$merged_state" "$merged_head" >&2
        exit 75
      fi
      if [[ $acquire_status -eq 1 ]]; then
        # The watch sets merge_turn_moved_head only for a non-empty head that differs; any other exit 1 is the queue's
        # own failure, which the wait printed.
        if [[ -n $merge_turn_moved_head ]]; then
          merge_turn_refuse "$pr_selector" "$merge_head" "$pr_repo" \
            "its head moved to $merge_turn_moved_head while it waited for the landing queue turn"
        fi
        merge_turn_refuse "$pr_selector" "$merge_head" "$pr_repo" \
          "the head was refused before the merge queued, or the landing queue wait failed: $merge_turn_queue_error"
      fi
      [[ $acquire_status -eq 0 ]] || {
        printf 'Cannot take the landing queue turn for PR %s (status %s); nothing was merged.\n' \
          "$pr_selector" "$acquire_status" >&2
        exit 2
      }
    fi
    # The gate runs again at the merge request, after the turn: the wait for the turn may outlast the move of
    # origin/main.
    main_movement_gate "$pr_selector" "$merge_head" "$tmp_dir/changed"
    # The state is read here, after the queue turn, so a pull request closed while the call waited is refused. GitHub
    # itself merges a closed pull request (pr-open.sh).
    pr_must_be_open "$pr_selector" "$pr_repo" || exit 2
    # gh's own merge line goes to stderr, so stdout carries the readback below and nothing else. A refused merge still
    # reads back: the readback decides between a merge that GitHub did make and a refusal.
    merge_status=0
    gh "${merge_args[@]}" >&2 || merge_status=$?
    # The readback is GitHub's state of the pull request after the merge. The merge counts only when GitHub shows it
    # merged at the head the verdict reviewed. A failure after the merge was sent exits 4: nothing is retried.
    readback=$(gh pr view "$pr_selector" "${repo_args[@]}" --json number,state,headRefOid,mergeCommit \
      --jq '[.number, .state, .headRefOid, (.mergeCommit.oid // "")] | @tsv') || {
      printf 'PR %s: the merge was sent, but its readback failed; the merge is not confirmed.\n' "$pr_selector" >&2
      exit 4
    }
    IFS=$'\t' read -r merged_number merged_state merged_head merge_commit <<< "$readback"
    if [[ "$merged_state" == MERGED && "$merged_head" == "$merge_head" && -n "$merge_commit" ]]; then
      merge_turn_report "$merged_number" "$merge_head" "$merged_state" "$merged_head" "$merge_commit"
      exit 0
    fi
    if [[ $merge_status -ne 0 ]]; then
      merge_turn_report "$merged_number" "$merge_head" "$merged_state" "$merged_head" "$merge_commit"
      printf 'PR %s: GitHub refused the merge (status %s); the readback shows state %s at head %s.\n' \
        "$pr_selector" "$merge_status" "$merged_state" "$merged_head" >&2
      if [[ $merged_state == MERGED ]]; then
        printf 'PR %s: the readback does not confirm the reviewed-head merge.\n' "$pr_selector" >&2
        exit 4
      fi
      exit 1
    fi
    merge_turn_report "$merged_number" "$merge_head" "$merged_state" "$merged_head" "$merge_commit"
    printf 'PR %s: the merge was sent, but the readback shows state %s at head %s, merge commit %s; ' \
      "$pr_selector" "$merged_state" "$merged_head" "${merge_commit:-none}" >&2
    printf 'the merge is not confirmed at the reviewed head %s.\n' "$merge_head" >&2
    exit 4
    ;;
  push)
    # The pushed text is checked in-process before git push runs, so a clone without the hooks path is covered
    # too: the source ref of each refspec (HEAD when the call names no refspec), the ref and branch names, and
    # every commit the push publishes — its message, identity, diff, decompressed `*.gz` blobs and designated
    # doc blobs. Credentials first, then the host patterns over all of it, then the generic rules over the
    # messages and docs. The pre-push hook still runs inside git push and applies the same stages.
    value_opts='^(-o|--push-option|--receive-pack|--exec|--repo)$'
    positional=()
    skip_next=0
    for arg in "${orig_args[@]}"; do
      if [[ $skip_next -eq 1 ]]; then
        skip_next=0
        continue
      fi
      if [[ "$arg" =~ $value_opts ]]; then
        skip_next=1
        continue
      fi
      [[ "$arg" == -* ]] || positional+=("$arg")
    done
    # The first positional is the remote; the rest are refspecs. A lone remote means HEAD, and a refspec's
    # source side is what its commits publish under — `feat`, `feat:main` or `+feat:main`. A `:dst` deletion
    # publishes no content.
    specs=()
    if [[ ${#positional[@]} -ge 2 ]]; then
      specs=("${positional[@]:1}")
    fi
    srcs=()
    names_file="$tmp_dir/push-names"
    : > "$names_file"
    if [[ ${#specs[@]} -eq 0 ]]; then
      srcs=(HEAD)
      git branch --show-current >> "$names_file" || {
        printf 'Cannot read the current branch name for the push check; nothing was pushed.\n' >&2
        exit 2
      }
    fi
    for spec in "${specs[@]}"; do
      spec=${spec#+}
      src=${spec%%:*}
      if [[ "$spec" == *:* ]]; then
        printf '%s\n%s\n' "$src" "${spec#*:}" >> "$names_file"
      else
        printf '%s\n' "$src" >> "$names_file"
      fi
      if [[ "$src" == HEAD ]]; then
        git branch --show-current >> "$names_file" || {
          printf 'Cannot read the current branch name for the push check; nothing was pushed.\n' >&2
          exit 2
        }
      fi
      [[ -n "$src" ]] && srcs+=("$src")
    done

    cred_list="$tmp_dir/cred.list"
    all_list="$tmp_dir/all.list"
    doc_list="$tmp_dir/doc.list"
    printf 'branch name\t%s\n' "$names_file" > "$cred_list"
    printf 'branch name\t%s\n' "$names_file" > "$all_list"
    : > "$doc_list"
    index=0
    for src in "${srcs[@]}"; do
      # The commits a push publishes: origin/main..src when main is an ancestor, or every commit no remote ref
      # reaches for a new branch. A failed listing stops the push.
      if git merge-base --is-ancestor origin/main "$src" 2>/dev/null; then
        commits=$(git rev-list "origin/main..$src") || {
          printf 'Cannot list origin/main..%s for the push check; nothing was pushed.\n' "$src" >&2
          exit 2
        }
      else
        commits=$(git rev-list "$src" --not --remotes) || {
          printf 'Cannot list the commits of %s for the push check; nothing was pushed.\n' "$src" >&2
          exit 2
        }
      fi
      while IFS= read -r sha; do
        [[ -n "$sha" ]] || continue
        collect_commit_texts "$sha" "$tmp_dir" "$index" "$cred_list" "$all_list" "$doc_list"
        index=$((index + 1))
      done <<< "$commits"
    done

    status=0
    "$scanner" --credential-check-list "$credential_values" "$cred_list" > "$tmp_dir/hit" || status=$?
    if [[ "$status" -eq 3 ]]; then
      cat -- "$tmp_dir/hit" >&2
      printf 'nothing was pushed; the round stops here: the kind named above is the reason.\n' >&2
      exit 3
    elif [[ "$status" -ne 0 ]]; then
      cat -- "$tmp_dir/hit" >&2
      exit "$status"
    fi
    "$scanner" --require-local-patterns --host-patterns-only --check-list "$all_list"
    "$scanner" --require-local-patterns --check-list "$doc_list"

    # The pre-push hook applies the same checks inside git push. Its refusal exits git's push with 1, so the
    # hook also writes the credential hit to this file, and the round's exit names the hit with code 3.
    hit_file="$tmp_dir/credential-hit"
    push_status=0
    CHARLIEBOT_CREDENTIAL_HIT_FILE="$hit_file" git push "${orig_args[@]}" || push_status=$?
    if [[ -s "$hit_file" ]]; then
      cat -- "$hit_file" >&2
      printf 'nothing was pushed; the round stops here: the kind named above is the reason.\n' >&2
      exit 3
    fi
    exit "$push_status"
    ;;
  *)
    usage
    exit 2
    ;;
esac
