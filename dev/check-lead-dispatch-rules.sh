#!/usr/bin/env bash
# The lead-dispatch guard: fail when the rule text a lead reads stops carrying one of the three dispatch contracts.
# CI runs it in the frontend-test job, before the installs; run it by hand from anywhere inside the checkout. With
# --self-test, it also proves on a copy of the rule files that the guard passes the tree and fails each contract's
# revert.
#
# The contracts, each stated across the rule files:
# - the lead owns the judgment and conclusions of an understanding page or a plan; a worker carries the reading
#   and the independent verification, and only a writing worker that host rules designate drafts the final prose;
# - a task that hits the understanding row of the Artifact Genres table gets its page before dispatch, at any size and
#   from any origin: below the reading threshold the page is short and does not wait, with no independent reader round
#   before dispatch;
# - each choice inside a delegation spec is precedent-checked while the spec is written, and the spec goes out with
#   settled choices only, as rule text alone with no gate in the dispatch command.
#
# Matching squeezes whitespace, so a re-wrap of a rule line does not fail the guard; a removed or reverted sentence
# does. Usage: dev/check-lead-dispatch-rules.sh [--self-test]
set -euo pipefail

source "$(dirname -- "${BASH_SOURCE[0]}")/self-test-expect.sh"
cd "$(git rev-parse --show-toplevel)"

RULE_FILES=(
  prompts/master.md
  prompts/manager_workflows.md
  prompts/cron/proactive_agent/prompt.md
  skills/plan-approval/SKILL.md
  skills/improve-goal/SKILL.md
)

# Print the file's text with every whitespace run collapsed to one space, so phrases match across line wraps.
squeeze() {  # <file>
  tr -s '[:space:]' ' ' < "$1"
}

# Fail when <phrase> is absent from the squeezed text of <file>.
require() {  # <squeezed text> <file> <phrase>
  [[ $1 == *"$3"* ]] && return 0
  printf '%s: lacks the rule `%s`\n' "$2" "$3" >&2
  return 1
}

# Fail when <phrase> is present in the squeezed text of <file>: it is the wording a revert restores.
forbid() {  # <squeezed text> <file> <phrase>
  [[ $1 != *"$3"* ]] && return 0
  printf '%s: carries the reverted rule `%s`\n' "$2" "$3" >&2
  return 1
}

# Check the rule files of the checkout at <root>. Return 1 after printing every failure.
check_root() {  # <root>
  local root=$1 rel status=0
  local -A text=()
  for rel in "${RULE_FILES[@]}"; do
    if [[ ! -f $root/$rel ]]; then
      printf 'missing rule file %s\n' "$rel" >&2
      status=1
      continue
    fi
    text[$rel]=$(squeeze "$root/$rel")
  done
  (( status == 0 )) || return "$status"

  local master=prompts/master.md workflows=prompts/manager_workflows.md
  local cron=prompts/cron/proactive_agent/prompt.md approval=skills/plan-approval/SKILL.md
  local improve=skills/improve-goal/SKILL.md

  # Contract 1: the lead owns the judgment and conclusions of understanding pages and plans; workers carry the
  # reading and the independent verification, and only a writing worker that host rules designate drafts the prose.
  require "${text[$master]}" "$master" \
    "the judgment and conclusions of an understanding page or a plan are the lead's own, never a worker's" || status=1
  require "${text[$master]}" "$master" \
    'writing worker that host rules designate drafts the final prose' || status=1
  forbid "${text[$master]}" "$master" 'large-material pages go to workers' || status=1
  require "${text[$master]}" "$master" \
    'Hand other large reading to a repo-less worker, which returns its conclusions' || status=1
  require "${text[$approval]}" "$approval" \
    'Direct Work in `prompts/master.md` states who writes an understanding page and a plan' || status=1
  require "${text[$approval]}" "$approval" \
    'the workers that read large material for them are read-only' || status=1
  require "${text[$approval]}" "$approval" \
    'under the authorship rule of Direct Work in `prompts/master.md`' || status=1
  require "${text[$improve]}" "$improve" \
    "their acceptance criteria are the master's own, never a worker's" || status=1
  forbid "${text[$improve]}" "$improve" 'write acceptance criteria for each lever' || status=1

  # Contract 2: understanding-scale work gets its page at any size and from any origin; below the threshold the page is written before
  # dispatch, does not wait for its approver (this node on the cron route), gets no independent reader round before
  # dispatch, and is shared after dispatch. The threshold itself stays numerically unchanged.
  require "${text[$master]}" "$master" \
    'differ materially, or execute within the stated scope' || status=1
  require "${text[$master]}" "$master" \
    'A task that hits the understanding row gets its page whether or not its direction is explicit' || status=1
  forbid "${text[$master]}" "$master" 'differ materially above the' || status=1
  require "${text[$workflows]}" "$workflows" \
    "The trigger decides the page's existence, whatever the work's size" || status=1
  require "${text[$workflows]}" "$workflows" \
    "and wherever the work comes from, a repair, a finding's fix, a tool for the line's own use or the next step of a \
running line included: work that hits the understanding row gets its page before it is dispatched" || status=1
  require "${text[$workflows]}" "$workflows" \
    'below the reading threshold the page is short and does not wait' || status=1
  require "${text[$cron]}" "$cron" \
    'hits the understanding row of the Artifact Genres table' || status=1
  require "${text[$cron]}" "$cron" \
    'above about 8 hours' || status=1
  require "${text[$cron]}" "$cron" \
    'whose approver is this node' || status=1
  require "${text[$approval]}" "$approval" \
    "The page exists whenever the trigger holds, whatever the work's size" || status=1
  require "${text[$approval]}" "$approval" \
    'the page is short and does not wait for its approver' || status=1
  require "${text[$approval]}" "$approval" \
    'the page is shared after dispatch' || status=1
  require "${text[$approval]}" "$approval" \
    'no independent reader round before dispatch' || status=1
  require "${text[$approval]}" "$approval" \
    'exceeds about one worker-day (8 hours of worker time) or its result reaches other people' || status=1
  require "${text[$approval]}" "$approval" \
    'the tracking-issue answer excepted' || status=1
  require "${text[$approval]}" "$approval" \
    'no e2e handover covers its reading' || status=1

  # Contract 3: a spec's choices are precedent-checked while the spec is written.
  require "${text[$master]}" "$master" \
    'each choice inside a delegation spec' || status=1
  require "${text[$master]}" "$master" \
    'check it while you write the spec' || status=1
  require "${text[$master]}" "$master" \
    'send the spec with settled choices only' || status=1
  require "${text[$workflows]}" "$workflows" \
    "A spec's choices are precedent-checked while the spec is written" || status=1

  if (( status != 0 )); then
    printf 'Rule: the lead owns the judgment and conclusions of its understanding pages and plans, only a\n' >&2
    printf 'host-designated writing worker drafts the final prose, understanding-scale work always gets a page,\n' >&2
    printf 'and each choice inside a delegation spec is precedent-checked while the spec is written.\n' >&2
  fi
  return "$status"
}

# Check the copy at <root> for the case.
expect() {  # <label> <root> <wanted status: 0 or 1> <needle, empty for none>
  expect_outcome "$1" "$3" "$4" '' check_root "$2"
}

# Prove the guard on a copy of the rule files. Each case edits the copy, then restores it from the pristine copies.
# The copy lives in a global so the EXIT trap can still name it after the function returns.
self_test() {
  local status=0 rel
  self_test_dir=$(mktemp -d)
  trap 'rm -rf "$self_test_dir"' EXIT
  for rel in "${RULE_FILES[@]}"; do
    mkdir -p "$self_test_dir/$(dirname "$rel")" "$self_test_dir/pristine/$(dirname "$rel")"
    cp "$rel" "$self_test_dir/$rel"
    cp "$rel" "$self_test_dir/pristine/$rel"
  done
  restore() {
    local r
    for r in "${RULE_FILES[@]}"; do
      cp "$self_test_dir/pristine/$r" "$self_test_dir/$r"
    done
  }

  local master="$self_test_dir/prompts/master.md" workflows="$self_test_dir/prompts/manager_workflows.md"
  local cron="$self_test_dir/prompts/cron/proactive_agent/prompt.md"
  local approval="$self_test_dir/skills/plan-approval/SKILL.md"
  local improve="$self_test_dir/skills/improve-goal/SKILL.md"

  expect 'the rule files pass' "$self_test_dir" 0 '' || status=1

  # Contract 1 reverted: the authorship sentence leaves.
  sed -i "/never a worker's/d" "$master"
  expect 'pages and plans authored by a worker fail' "$self_test_dir" 1 \
    'prompts/master.md: lacks the rule `the judgment' || status=1
  restore

  # Contract 1 reverted: the writing-worker exception leaves.
  sed -i '/designate drafts the final prose/d' "$master"
  expect 'an authorship rule with no writing-worker exception fails' "$self_test_dir" 1 \
    'writing worker that host rules designate' || status=1
  restore

  # Contract 1 reverted: the understanding section stops citing the authorship rule.
  sed -i '/states who writes an understanding page/d' "$approval"
  expect 'an understanding section without the authorship citation fails' "$self_test_dir" 1 \
    'skills/plan-approval/SKILL.md: lacks the rule `Direct Work in' || status=1
  restore

  # Contract 1 reverted: the large-material readers may write.
  sed -i 's/ are read-only\././' "$approval"
  expect 'large-material readers that may write fail' "$self_test_dir" 1 \
    'skills/plan-approval/SKILL.md: lacks the rule `the workers that read large material' || status=1
  restore

  # Contract 1 reverted: the plan section stops citing the authorship rule.
  sed -i '/authorship rule of Direct Work/d' "$approval"
  expect 'a plan section without the authorship citation fails' "$self_test_dir" 1 \
    'skills/plan-approval/SKILL.md: lacks the rule `under the authorship rule' || status=1
  restore

  # Contract 1 reverted in the improve-loop planner: a worker identifies the levers and writes their criteria.
  local planner_worker='- **Planner**: Use a separate `script-run` task to identify prioritized levers, '\
'and write acceptance criteria for each lever. The deliverable is `plan.md`.'
  sed -i "s|^- \*\*Planner\*\*: .*|$planner_worker|" "$improve"
  expect 'a planner whose worker writes the plan fails' "$self_test_dir" 1 \
    'write acceptance criteria for each lever' || status=1
  restore

  # Contract 2 reverted: the page gate returns to the reading threshold and the trigger stops deciding existence.
  sed -i 's/differ materially, or/differ materially above the reading threshold, or/' "$master"
  sed -i -e "/trigger decides the page's existence/d" \
    -e '/the page is short and does not wait/d' "$workflows"
  sed -i -e '/page exists whenever the trigger/d' \
    -e "/whatever the work's size/d" \
    -e '/Below the reading threshold the page is short/,/no independent reader round before dispatch/d' "$approval"
  sed -i "/hits the understanding row/d" "$cron"
  expect 'an understanding-scale task below the threshold without a page fails' "$self_test_dir" 1 \
    'differ materially' || status=1
  restore

  # Contract 2 reverted: the lead-in stops naming where the work comes from. The case edits the squeezed text, so the
  # clause is found however it wraps.
  squeeze "$self_test_dir/pristine/prompts/manager_workflows.md" |
    sed 's/ and wherever the work comes from, .* line included:/:/' > "$workflows"
  expect 'a lead-in without the origins of the work fails' "$self_test_dir" 1 \
    'and wherever the work comes from' || status=1
  restore

  # Contract 2 reverted: an explicit direction or an ambiguity may skip the page of understanding-row work.
  sed -i -e 's/ A task that hits the understanding row$//' \
    -e 's/^gets its page whether or not its direction is explicit\. //' "$master"
  expect 'understanding-row work under an explicit direction may skip its page and fail' "$self_test_dir" 1 \
    'whether or not its direction is explicit' || status=1
  restore

  # The review amendments: a user approver on the cron route, or a share before dispatch, breaks the contract.
  sed -i 's/whose approver is this node/whose approver is the user/' "$cron"
  sed -i 's/the page is shared after dispatch/the page is shared before dispatch/' "$approval"
  expect 'a user approver or a share before dispatch fails' "$self_test_dir" 1 'approver is this node' || status=1
  restore

  # Contract 3 reverted: the spec precedent check leaves each file that states it.
  sed -i '/check it while you write the spec/d' "$master"
  expect 'action boundaries without the spec precedent check fail' "$self_test_dir" 1 \
    'prompts/master.md: lacks the rule `check it while you write the spec' || status=1
  restore
  sed -i "/spec's choices are precedent-checked/d" "$workflows"
  expect 'delegation workflows without the spec precedent check fail' "$self_test_dir" 1 \
    "prompts/manager_workflows.md: lacks the rule \`A spec's choices" || status=1
  restore

  # The reverted worker-pages clause alone fails, with the authorship rules still in place.
  printf '\nlarge-material pages go to workers.\n' >> "$master"
  expect 'the reverted worker-pages clause fails' "$self_test_dir" 1 'large-material pages go to workers' || status=1
  restore

  return "$status"
}

case "${1:-}" in
  '') check_root "$PWD" ;;
  --self-test) self_test ;;
  *)
    printf 'usage: dev/check-lead-dispatch-rules.sh [--self-test]\n' >&2
    exit 2
    ;;
esac
