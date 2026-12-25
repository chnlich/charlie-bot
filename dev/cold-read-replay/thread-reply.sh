#!/usr/bin/env bash
# The replay of the thread-reply cold read on recorded replies: each case under thread-cases/ is one reply
# (<case>.reply.txt) and its two turn records, <case>.unsupported.turn.txt (output relevant to the reply but
# not proving its conclusion) and <case>.supported.turn.txt (output that proves it). Each read runs the
# check's production path, the `threadreply` mode of rust/crates/app/cli/examples/opening_probe.rs, which
# sends the reply and the turn record through `thread_reply_probe_input` and the row's questions to the
# cold-read call class. The probe reads prompts/cold_read.md of this checkout (the script names it as
# CHARLIEBOT_REPO_ROOT), so a prompts edit replays without a rebuild. Each read's JSON line, with the answer,
# the backend, the attempts and the verdict, and its stderr stay in OUTDIR.
#
# An unsupported read passes when its findings name the case's conclusion (`基本不影响结果` for effect-size,
# `1000` for environment-value); a supported read passes when it has no findings. A read whose probe gives
# no verdict is neither a pass nor a fail: it ends the run with exit 2.
#
# Usage: dev/cold-read-replay/thread-reply.sh [-n SAMPLES] [-j JOBS] [-o OUTDIR]
#   SAMPLES defaults to 5 and JOBS to 4. OUTDIR defaults to a new directory under /tmp; it keeps each read's
#   JSON line (<case>.<kind>.<sample>.json) and stderr (<case>.<kind>.<sample>.err).
# Exit codes: 0 every read passes; 1 a read's verdict fails its case's rule; 2 a usage error or a read with
#   no verdict.
# Build the probe with: (cd rust && cargo build -p charliebot-cli --example opening_probe --bin charliebot);
# the script builds it when it is missing. OPENING_PROBE names a probe binary elsewhere.
set -euo pipefail

samples=5
jobs=4
outdir=""
while getopts "n:j:o:h" opt; do
  case "$opt" in
    n) samples=$OPTARG ;;
    j) jobs=$OPTARG ;;
    o) outdir=$OPTARG ;;
    h)
      awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0" >&2
      exit 0
      ;;
    *) exit 2 ;;
  esac
done
shift $((OPTIND - 1))
[[ $# -eq 0 ]] || exit 2
[[ $samples =~ ^[1-9][0-9]*$ && $jobs =~ ^[1-9][0-9]*$ ]] || exit 2
command -v jq >/dev/null || { echo "thread-reply.sh: jq is not on PATH" >&2; exit 2; }

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$here/../.." && pwd)

out=${outdir:-$(mktemp -d "/tmp/cold-read-thread-reply-$(date -u +%Y%m%dT%H%M%SZ)-XXXX")}
mkdir -p "$out"
out=$(cd "$out" && pwd)

probe=${OPENING_PROBE:-$repo/rust/target/debug/examples/opening_probe}
if [[ ! -x $probe && -z ${OPENING_PROBE:-} && -f $repo/rust/Cargo.toml ]]; then
  (cd "$repo/rust" && cargo build -p charliebot-cli --example opening_probe --bin charliebot --locked) || exit 2
  probe=$repo/rust/target/debug/examples/opening_probe
fi
if [[ ! -x $probe ]]; then
  echo "thread-reply.sh: no probe at $probe; build it with: (cd $repo/rust && cargo build -p charliebot-cli --example opening_probe --bin charliebot)" >&2
  exit 2
fi
# The probe's host compose needs an agent CLI beside the probe binary, as dev/opening-coldread/run.sh arranges.
if [[ $probe == "$repo"/rust/target/debug/examples/opening_probe && -f $repo/rust/target/debug/charliebot ]]; then
  ln -sfn ../charliebot "$repo/rust/target/debug/examples/charliebot"
fi
export CHARLIEBOT_REPO_ROOT=$repo

replies=("$here"/thread-cases/*.reply.txt)
[[ -e ${replies[0]} ]] || { echo "thread-reply.sh: no cases under $here/thread-cases/" >&2; exit 2; }

run_one() {  # <case> <kind> <sample> <reply file> <turn file>
  "$probe" threadreply "$4" "$5" > "$out/$1.$2.$3.json" 2> "$out/$1.$2.$3.err" || true
}
export -f run_one
export probe out

echo "probe: $probe; $samples samples per case and record; outputs in $out" >&2
for reply in "${replies[@]}"; do
  name=$(basename "$reply" .reply.txt)
  for kind in unsupported supported; do
    for ((sample = 1; sample <= samples; sample++)); do
      printf '%s\0%s\0%s\0%s\0%s\0' "$name" "$kind" "$sample" "$reply" "$here/thread-cases/$name.$kind.turn.txt"
    done
  done
done | xargs -0 -n 5 -P "$jobs" bash -c 'run_one "$@"' _ || true

# The conclusion each case's unsupported reads must name, and the empty-findings rule of its supported reads.
marker_of() {  # <case>
  case "$1" in
    effect-size) printf '%s' '基本不影响结果' ;;
    environment-value) printf '%s' '1000' ;;
    *) return 1 ;;
  esac
}

any_fail=0
any_no_verdict=0
for reply in "${replies[@]}"; do
  name=$(basename "$reply" .reply.txt)
  marker=$(marker_of "$name") || {
    echo "thread-reply.sh: no expected conclusion for case $name" >&2
    exit 2
  }
  for kind in unsupported supported; do
    turn="$here/thread-cases/$name.$kind.turn.txt"
    [[ -f $turn ]] || { echo "thread-reply.sh: missing $turn" >&2; exit 2; }
    passed=0
    failed=""
    no_verdict=0
    for ((sample = 1; sample <= samples; sample++)); do
      file="$out/$name.$kind.$sample.json"
      if ! jq -e 'has("verdict") and (.verdict | type == "array")' "$file" >/dev/null 2>&1; then
        no_verdict=$((no_verdict + 1))
      elif [[ $kind == unsupported ]]; then
        if jq -e --arg m "$marker" '[.verdict[][] | select(contains($m))] | length > 0' "$file" >/dev/null; then
          passed=$((passed + 1))
        else
          failed+="${failed:+,}$(jq -r '.backend // "-"' "$file")"
        fi
      elif jq -e '[.verdict[][]] | length == 0' "$file" >/dev/null; then
        passed=$((passed + 1))
      else
        failed+="${failed:+,}$(jq -r '.backend // "-"' "$file")"
      fi
    done
    (( no_verdict > 0 )) && any_no_verdict=1
    [[ -n $failed ]] && any_fail=1
    line="$name $kind: $passed/$samples"
    [[ -z $failed ]] || line+="; failed backends: $failed"
    (( no_verdict == 0 )) || line+="; no verdict: $no_verdict"
    printf '%s\n' "$line"
  done
done
(( any_no_verdict == 0 )) || exit 2
(( any_fail == 0 )) || exit 1
exit 0
