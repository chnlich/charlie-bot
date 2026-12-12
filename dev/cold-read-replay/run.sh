#!/usr/bin/env bash
# The replay of the web-reply cold read on recorded replies: each case file is one reply text, and each sample is one
# independent read of it by the reply questions in `prompts/cold_read.md`.
#
# The probe input is composed as `cold_read::text_probe_input` composes it: the reply text, a blank line, the SHORTHAND
# RULE block (the shorthand paragraph of `prompts/master.md` and a CHECKED line), a blank line, then the questions. Each
# read runs through `charliebot backend run --call probe --one-shot`, the probe's own one-shot path, so the backend, its
# model, its effort and its account come from the `backends` config that the server reads. The probe runs on this host,
# where the account signs in. The reads run in OUTDIR, not in the repository, so no project file joins the prompt.
# `judge.mjs` judges each answer by the verdict rules of `cold_read_answer`.
#
# Usage: dev/cold-read-replay/run.sh [-n SAMPLES] [-j JOBS] [-o OUTDIR] [CASE_FILE...]
#   SAMPLES defaults to 10 and JOBS to 4. CASE_FILE defaults to every dev/cold-read-replay/cases/*.txt. OUTDIR defaults
#   to a new directory under /tmp; it keeps the resolved probe option, each composed input, each answer, each read's
#   stderr and verdicts.txt.
# Exit codes: 0 every answer has the reply shape; 1 an answer lacks it (judge.mjs names it); a failed read stops
#   the run.
set -euo pipefail

samples=10
jobs=4
outdir=""
while getopts "n:j:o:h" opt; do
  case "$opt" in
    n) samples=$OPTARG ;;
    j) jobs=$OPTARG ;;
    o) outdir=$OPTARG ;;
    h)
      sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//' >&2
      exit 0
      ;;
    *) exit 2 ;;
  esac
done
shift $((OPTIND - 1))

repo=$(git rev-parse --show-toplevel)
here=$repo/dev/cold-read-replay

cases=()
if [[ $# -gt 0 ]]; then
  for case in "$@"; do
    cases+=("$(realpath "$case")")
  done
else
  cases=("$here"/cases/*.txt)
fi

out=${outdir:-$(mktemp -d "/tmp/cold-read-replay-$(date -u +%Y%m%dT%H%M%SZ)-XXXX")}
mkdir -p "$out"
out=$(cd "$out" && pwd)

# The probe option as the server resolves it: its backends.options entry, which holds no key.
charliebot backend resolve --call probe > "$out/option.json"

# The reply system prompt and questions, as `cold_read::load_prompt_pair` reads them from the section markers.
section() {  # <section name>
  awk -v name="$1" '
    $0 == "<!-- section: " name " -->" { on = 1; next }
    /^<!-- section: / { on = 0 }
    on
  ' "$repo/prompts/cold_read.md"
}
system_prompt=$(section reply_system_prompt)
questions=$(section reply_questions)
if [[ -z "$system_prompt" || -z "$questions" ]]; then
  echo "prompts/cold_read.md lacks the reply_system_prompt or reply_questions section" >&2
  exit 2
fi
printf '%s\n' "$system_prompt" > "$out/system.md"

# The shorthand paragraph of the Naming section, from its opening sentence to the blank line after it.
paragraph=$(awk '
  /^## Naming/ { in_section = 1; next }
  /^## / && in_section { exit }
  in_section && /A shorthand is a short name/ { on = 1 }
  on && /^$/ { exit }
  on { print }
' "$repo/prompts/master.md")
if [[ -z "$paragraph" ]]; then
  echo "prompts/master.md has no shorthand paragraph in its Naming section" >&2
  exit 2
fi
# The replay's cases name no library id, so the CHECKED line is `none`; a case that names one fails here.
for case in "${cases[@]}"; do
  if grep -q 'T[0-9]' "$case"; then
    echo "$case names a T<id>; the replay's CHECKED line would need that id" >&2
    exit 2
  fi
done
rule=$(printf 'SHORTHAND RULE\n%s\nCHECKED: none' "$paragraph")

export out rule questions
export system_file="$out/system.md"

run_one() {  # <case file> <sample number>
  local name
  name=$(basename "$1" .txt)
  { cat "$1"; printf '\n\n%s\n\n%s' "$rule" "$questions"; } > "$out/$name.$2.input"
  charliebot backend run --call probe --one-shot "$system_file" --task-file "$out/$name.$2.input" \
    > "$out/$name.$2.answer.tmp" 2> "$out/$name.$2.err"
  mv "$out/$name.$2.answer.tmp" "$out/$name.$2.answer"
}
export -f run_one

echo "probe: $out/option.json; $samples samples per case; outputs in $out" >&2
cd "$out"
for case in "${cases[@]}"; do
  for ((sample = 1; sample <= samples; sample++)); do
    printf '%s\0%s\0' "$case" "$sample"
  done
done | xargs -0 -n 2 -P "$jobs" bash -c 'run_one "$@"' _

judge_status=0
node "$here/judge.mjs" "$out"/*.answer | tee "$out/verdicts.txt" || judge_status=$?
echo "verdicts: $out/verdicts.txt" >&2
exit "$judge_status"
