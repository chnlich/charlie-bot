#!/usr/bin/env bash
# The one leak scanner of the repository and of the improve round. Its modes:
#
#   (no argument)                       scan the tracked files, or the files named, with the repository rules
#   --stdin                             scan stdin with the repository rules and the host patterns
#   --check-list <list>                 scan each `field<TAB>path` line of the list file, in one process
#   --credential-values                 print the credential values this process holds, one `kind<TAB>value` per line
#   --credential-check <values> <field> scan stdin for the exact value of any credential in the values file
#   --credential-check-list <values> <list>  scan each `field<TAB>path` line of the list file, in one process
#
# Front options: --require-local-patterns fails closed when the local pattern file is missing, unreadable
# or empty outside comments (--stdin, --check-list and file mode); --host-patterns-only scans with the
# local patterns alone, skipping the built-in rules (--stdin and --check-list). Any other --option exits 2.
#
# Exit codes: 0 clean, 1 a pattern hit, 2 a setup refusal (nothing was checked), 3 a credential hit.
# A credential hit prints the kind and the field; it never prints the value or the matched text.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

# In memory: the directory holds the credential values, those fetched from 1Password included.
tmp_dir=$(mktemp -d /dev/shm/charliebot-leak.XXXXXXXX)
trap 'rm -rf "$tmp_dir"' EXIT
tmp_patterns="$tmp_dir/patterns"
: > "$tmp_patterns"
source "$script_dir/leak-patterns.sh"

built_in_regex='[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}|/data/(checkpoints|datasets|home)/|/home/[^/[:space:]]+/|\.ts\.net\b|[a-z][a-z0-9-]{2,}\.slack\.com'

# The built-in rule refuses every UUID except the session id of a View line. Two forms admit it: the chat view,
# `View: /<path>?...session=<id>` — the `session=` value may sit among other query parameters — and the session's
# events page, `View: /sessions/<id>/events`, each as `View:` or `View (not-found):` and each with or without a
# query. The landing rule requires that line for a session-page change (AGENTS.md, Web UI Changes), and both readers
# take it as written: github-post.sh pr-merge reads the lines that start with `View:` or `View (not-found):`, and
# `charliebot land` judges the session through the tasks crate's ViewLine::session. session_view_mask replaces that
# one value with a placeholder before the rule runs, so the same UUID on the line's other parameters, on a View line
# in a diff's added text, or on any other line, still matches; on an events-path line only the path id is masked, so a
# `session=` value in its query is still scanned.
session_view_uuid='[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-5][0-9a-fA-F]{3}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}'
session_view_events='^View( \(not-found\))?:[[:space:]]*\/sessions\/'"$session_view_uuid"'\/events(\?|[[:space:]]|$)'
# The query mask runs first, on lines that are not of the events form, so its address reads each line before the
# events mask rewrites it; an events line's `session=` query value then stays scanned. The order is load-bearing.
session_view_mask="/$session_view_events/!s/^(View( \(not-found\))?:[[:space:]]*\/[^[:space:]?]*\?([^[:space:]]*&)?session=)"
session_view_mask+="$session_view_uuid"
session_view_mask+='([&[:space:]]|$)/\1admitted-session-id\4/'$'\n'
session_view_mask+="/$session_view_events/s/^(View( \(not-found\))?:[[:space:]]*\/sessions\/)"
session_view_mask+="$session_view_uuid"
session_view_mask+='/\1admitted-session-id/'

# A credential value shorter than this is left out of the check. The shortest credential this profile home holds is 25
# characters; values of 11 characters and fewer are region names, booleans, ports and short user names, which ordinary
# text carries, so an exact match on them would refuse text that holds no credential.
readonly CREDENTIAL_MIN_LENGTH=12

# A credentials.yaml leaf whose last key segment is one of these names holds no credential, so the check leaves it out.
# The match is on the whole segment: `gemini.model` is left out and `gemini.model_key` is still checked. The reason for
# each name:
#   description  free text that describes an account or a provider in words; it grants no access
#   model        the name of a model, the id a request selects; it names what to call and grants no access
#   client_id    the public identifier of an OAuth client; it appears in authorization URLs, and the client secret is a
#                separate leaf that stays checked
#   app_id       the public identifier of a Feishu (Lark) app; the app secret is a separate leaf that stays checked
# Admission rule: a name joins this list only after a real false refusal, reported through the parent session. A missed
# secret leaks silently while a false refusal is loud, so the list grows from evidence and never in advance.
readonly CREDENTIAL_NON_SECRET_KEYS=(
  description
  model
  client_id
  app_id
)

# The environment variables that hold a login token or an API key of the run. The round's environment holds the
# member's login under the first three names; the rest are the review key and the GitHub tokens that `gh` reads.
readonly CREDENTIAL_ENV_NAMES=(
  ANTHROPIC_AUTH_TOKEN
  CLAUDE_CODE_OAUTH_TOKEN
  CHARLIEBOT_RUN_TOKEN
  CHARLIE_CODE_API_KEY
  GH_TOKEN
  GITHUB_TOKEN
)

# The leaves of a credentials file: each `section.key` of a two-space leaf and each top-level scalar, except the leaves
# whose last key segment is in CREDENTIAL_NON_SECRET_KEYS. Every leaf is parsed the same way, so a non-secret leaf that
# the reader cannot read still stops the read. The file is read as the subset the profile home writes (section lines,
# two-space `key: value` leaves, comments). Any other line stops the read with exit 2, so a value this reader cannot see
# never passes unchecked. The message names the line, never its text.
# A leaf written as a 1Password reference is not a value: its path goes to <references file> and the value is fetched.
credentials_yaml_leaves() {  # <credentials file> <references file>
  LC_ALL=C awk -v min="$CREDENTIAL_MIN_LENGTH" -v file="$1" -v references="$2" -v non_secret="${CREDENTIAL_NON_SECRET_KEYS[*]}" '
    BEGIN {
      count = split(non_secret, names, " ")
      for (i = 1; i <= count; i++) non_secret_names[names[i]] = 1
    }
    function fail(message) {
      printf "%s line %d: %s\n", file, NR, message > "/dev/stderr"
      exit 2
    }
    function leaf(path, rest,   value, last) {
      if (substr(rest, 1, 1) == "\"") {
        if (rest !~ /^"[^"\\]*"[ \t]*(#.*)?$/) fail("a double-quoted value this reader cannot read")
        value = substr(rest, 2)
        sub(/".*$/, "", value)
      } else if (substr(rest, 1, 1) == "'\''") {
        if (rest !~ /^'\''[^'\'']*'\''[ \t]*(#.*)?$/) fail("a single-quoted value this reader cannot read")
        value = substr(rest, 2)
        sub(/'\''.*$/, "", value)
      } else {
        if (rest ~ /^[][{}&*!|>%@`]/) fail("a value this reader cannot read")
        value = rest
        sub(/[ \t]+#.*$/, "", value)
        sub(/[ \t]+$/, "", value)
      }
      last = path
      sub(/.*\./, "", last)
      if (last in non_secret_names) return
      if (index(value, "op://") == 1) { print path > references; return }
      if (length(value) >= min) printf "credentials.yaml leaf %s\t%s\n", path, value
    }
    { sub(/\r$/, "") }
    /^[ \t]*(#.*)?$/ { next }
    /^[A-Za-z0-9_.-]+:/ {
      key = $0
      sub(/:.*$/, "", key)
      rest = substr($0, length(key) + 2)
      sub(/^[ \t]+/, "", rest)
      if (rest == "" || rest ~ /^#/) {
        section = key
      } else {
        section = ""
        leaf(key, rest)
      }
      next
    }
    /^  [A-Za-z0-9_.-]+:/ {
      if (section == "") fail("a leaf outside a section")
      key = substr($0, 3)
      sub(/:.*$/, "", key)
      rest = substr($0, length(key) + 4)
      sub(/^[ \t]+/, "", rest)
      if (rest == "" || rest ~ /^#/) next
      leaf(section "." key, rest)
      next
    }
    { fail("a line this reader does not parse") }
  ' "$1"
}

# The value of each referenced leaf, from the CharlieBot server through the `charliebot` command. One that cannot be
# read stops the call, naming it: a value the check does not hold would pass unchecked.
referenced_credential_values() {  # <credentials file> <references file>
  local path value
  [[ -f $2 ]] || return 0
  while IFS= read -r path; do
    value=$(charliebot release-helper credential-key "$1" "$path") || {
      printf 'cannot read the referenced credential credentials.%s\n' "$path" >&2
      return 2
    }
    if [[ $value == *$'\n'* ]]; then
      printf 'the referenced credential credentials.%s holds a value that spans lines\n' "$path" >&2
      return 2
    fi
    printf 'credentials.yaml leaf %s\t%s\n' "$path" "$value"
  done < "$2"
}

# The string values that a jq filter selects from a JSON credentials file, each as `kind<TAB>value`. A value that spans
# lines fails the filter, and a file that does not parse fails the read; both stop with exit 2.
json_credential_values() {  # <kind> <file> <jq filter>
  local kind=$1 file=$2 filter=$3 values line
  values=$(jq -r "$filter" "$file") || {
    printf '%s cannot be read as JSON, or holds a value that spans lines: %s\n' "$kind" "$file" >&2
    return 2
  }
  while IFS= read -r line; do
    printf '%s\t%s\n' "$kind" "$line"
  done <<< "$values"
}

# Every credential value of this process, as `kind<TAB>value`, shorter values left out. The sources are the profile
# home's credentials file, the environment names above, the Claude credentials file of the config directory in use and
# the Codex auth.json of CODEX_HOME. A source that does not exist contributes nothing; a source that exists and cannot be
# read stops the call with exit 2 before anything is printed.
credential_values() {
  local profile_home=${CHARLIEBOT_HOME:-$HOME/.charliebot}
  local claude_file=${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json
  local codex_file=${CODEX_HOME:-$HOME/.codex}/auth.json
  local all="$tmp_dir/all-values" name
  profile_home=${profile_home/#\~/$HOME}
  : > "$all"

  if [[ -e $profile_home/credentials.yaml || -L $profile_home/credentials.yaml ]]; then
    credentials_yaml_leaves "$profile_home/credentials.yaml" "$tmp_dir/references" >> "$all" || return 2
    referenced_credential_values "$profile_home/credentials.yaml" "$tmp_dir/references" >> "$all" || return 2
  fi
  for name in "${CREDENTIAL_ENV_NAMES[@]}"; do
    [[ -n ${!name-} ]] || continue
    if [[ ${!name} == *$'\n'* ]]; then
      printf 'the environment variable %s holds a value that spans lines\n' "$name" >&2
      return 2
    fi
    printf 'environment variable %s\t%s\n' "$name" "${!name}" >> "$all"
  done
  if [[ -e $claude_file || -L $claude_file ]]; then
    json_credential_values 'Claude credentials file' "$claude_file" \
      '[paths(type == "string") as $p | select(($p[-1] | tostring) | test("token$"; "i")) | getpath($p)]
       | if any(contains("\n")) then error("a value spans lines") else .[] end' >> "$all" || return 2
  fi
  if [[ -e $codex_file || -L $codex_file ]]; then
    json_credential_values 'Codex auth.json' "$codex_file" \
      '[((.tokens // {}) | to_entries[] | select(.key | test("token$"; "i")) | .value | strings),
        (.OPENAI_API_KEY | strings)]
       | if any(contains("\n")) then error("a value spans lines") else .[] end' >> "$all" || return 2
  fi
  LC_ALL=C awk -v min="$CREDENTIAL_MIN_LENGTH" '
    { value = substr($0, index($0, "\t") + 1); if (length(value) >= min) print }
  ' "$all"
}

# Scan stdin for the exact value of any credential in the values file. The values come from the file, never from an
# argument, and the scan matches them as fixed strings. The first hit prints the kind and the field, then exits 3.
credential_check() {  # <values file> <field>
  local values=$1 field=$2 status=0
  [[ -r $values ]] || {
    printf 'cannot read the credential values file: %s\n' "$values" >&2
    return 2
  }
  LC_ALL=C awk -v values="$values" -v field="$field" '
    BEGIN {
      count = 0
      while ((getline line < values) > 0) {
        tab = index(line, "\t")
        kinds[++count] = substr(line, 1, tab - 1)
        secrets[count] = substr(line, tab + 1)
      }
    }
    {
      for (i = 1; i <= count; i++) {
        if (index($0, secrets[i]) > 0) {
          printf "Credential hit in %s: %s\n", field, kinds[i]
          exit 3
        }
      }
    }
  ' || status=$?
  return "$status"
}

# Check every text of one list in this one process, so a caller with many fields pays one interpreter start. The list
# holds one `field<TAB>path` line per text and every named file must be readable. The first hit prints its kind and
# field and exits 3; a clean list exits 0; a list or a text the process cannot read exits 2.
credential_check_list() {  # <values file> <list file>
  local values=$1 list=$2 field='' path='' status=0
  [[ -f $list && -r $list ]] || {
    printf 'cannot read the credential check list: %s\n' "$list" >&2
    return 2
  }
  while IFS=$'\t' read -r field path || [[ -n $field || -n $path ]]; do
    [[ -n "$field" ]] || continue
    [[ -f $path && -r $path ]] || {
      printf 'cannot read the text for %s: %s\n' "$field" "$path" >&2
      return 2
    }
    credential_check "$values" "$field" < "$path" && continue
    status=$?
    return "$status"
  done < "$list"
  return 0
}

# The built-in rules over one text: the admitted session values are masked, then the rule runs on the result. <text> is
# the file to scan and <matches> receives the matching lines. Exit 0 is a match, 1 no match, 2 a masking failure.
built_in_matches() {  # <text> <matches>
  sed -E "$session_view_mask" "$1" > "$2.masked" || return 2
  grep -aiEn "$built_in_regex" "$2.masked" > "$2"
}

# The feishu rule over one text: candidate hosts minus the documented placeholders. <text> is the file to scan and
# <matches> receives the matching lines. Exit 0 is a match, 1 no match, 2 a scan failure. The greps run without a
# leading `!`: inside `!` the recorded status is the inverted one, which turns a clean read into a hit.
feishu_matches() {  # <text> <matches>
  local status
  grep -aiEn '[a-z0-9]{6,}\.feishu\.cn' "$1" > "$2.candidates" && status=0 || status=$?
  [[ "$status" -ne 1 ]] || return 1
  [[ "$status" -eq 0 ]] || return "$status"
  grep -vE 'open\.feishu\.cn|<tenant>\.feishu\.cn|xxx\.feishu\.cn' "$2.candidates" > "$2" && status=0 || status=$?
  [[ "$status" -ne 1 ]] || return 1
  return "$status"
}

require_local_patterns=0
host_patterns_only=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --require-local-patterns) require_local_patterns=1; shift ;;
    --host-patterns-only) host_patterns_only=1; shift ;;
    --stdin|--check-list|--credential-values|--credential-check|--credential-check-list) break ;;
    --*) printf 'unknown option: %s\n' "$1" >&2; exit 2 ;;
    *) break ;;
  esac
done

load_patterns() {
  if (( require_local_patterns )); then
    load_host_patterns --require
  else
    load_host_patterns
  fi
}

case "${1:-}" in
  --credential-values)
    [[ $# -eq 1 ]] || { printf 'usage: --credential-values takes no argument\n' >&2; exit 2; }
    credential_values
    exit
    ;;
  --credential-check)
    [[ $# -eq 3 ]] || { printf 'usage: --credential-check <values file> <field>, with the text on stdin\n' >&2; exit 2; }
    credential_check "$2" "$3"
    exit
    ;;
  --credential-check-list)
    [[ $# -eq 3 ]] || { printf 'usage: --credential-check-list <values file> <list of field<TAB>path lines>\n' >&2; exit 2; }
    credential_check_list "$2" "$3"
    exit
    ;;
  --check-list)
    # One process scans every `field<TAB>path` text of the list with the leak rules: the local host patterns
    # plus the built-in and feishu rules unless --host-patterns-only. The first hit prints `Leak hit in
    # <field>:` and the matched lines, and exits 1; a list or a text the process cannot read exits 2.
    [[ $# -eq 2 ]] || { printf 'usage: --check-list <list of field<TAB>path lines>\n' >&2; exit 2; }
    list=$2
    [[ -f $list && -r $list ]] || { printf 'cannot read the check list: %s\n' "$list" >&2; exit 2; }
    load_patterns
    field='' path=''
    while IFS=$'\t' read -r field path || [[ -n $field || -n $path ]]; do
      [[ -n $field ]] || continue
      [[ -f $path && -r $path ]] || { printf 'cannot read the text for %s: %s\n' "$field" "$path" >&2; exit 2; }
      if (( ! host_patterns_only )); then
        if built_in_matches "$path" "$tmp_dir/matches"; then
          printf 'Leak hit in %s:\n' "$field"
          cat "$tmp_dir/matches"
          exit 1
        else
          status=$?
          [[ "$status" -eq 1 ]] || exit "$status"
        fi
        if feishu_matches "$path" "$tmp_dir/matches"; then
          printf 'Leak hit in %s:\n' "$field"
          cat "$tmp_dir/matches"
          exit 1
        else
          status=$?
          [[ "$status" -eq 1 ]] || exit "$status"
        fi
      fi
      if [[ -s $tmp_patterns ]]; then
        if grep -aiEn -f "$tmp_patterns" "$path" > "$tmp_dir/matches"; then
          printf 'Leak hit in %s (host patterns):\n' "$field"
          cat "$tmp_dir/matches"
          exit 1
        else
          status=$?
          [[ "$status" -eq 1 ]] || exit "$status"
        fi
      fi
    done < "$list"
    printf 'Summary: 0 matches\n'
    exit 0
    ;;
esac

# Stdin mode scans one text with the full rules: built-in rules plus host patterns,
# with no path test, so text cannot slip past the check by suffix or location.
# It exits 1 on a hit, 0 on clean text, and 2 when the pattern file is unreadable.
if [[ "${1:-}" == '--stdin' ]]; then
  [[ $# -eq 1 ]] || { printf 'usage: --stdin takes no argument; the text arrives on stdin\n' >&2; exit 2; }
  load_patterns
  cat > "$tmp_dir/content"
  matches=0
  if (( ! host_patterns_only )); then
    if built_in_matches "$tmp_dir/content" "$tmp_dir/matches"; then
      printf 'Built-in pattern matches in stdin:\n'
      cat "$tmp_dir/matches"
      matches=$((matches + 1))
    else
      status=$?
      [[ "$status" -eq 1 ]] || exit "$status"
    fi
    if feishu_matches "$tmp_dir/content" "$tmp_dir/matches"; then
      printf 'Built-in pattern matches in stdin:\n'
      cat "$tmp_dir/matches"
      matches=$((matches + 1))
    else
      status=$?
      [[ "$status" -eq 1 ]] || exit "$status"
    fi
  fi
  if [[ -s "$tmp_patterns" ]]; then
    if grep -aiEn -f "$tmp_patterns" "$tmp_dir/content" > "$tmp_dir/matches"; then
      printf 'Host pattern matches in stdin (patterns: %s)\n' "$extra_patterns_file"
      cat "$tmp_dir/matches"
      matches=$((matches + 1))
    else
      status=$?
      [[ "$status" -eq 1 ]] || exit "$status"
    fi
  fi
  printf 'Summary: %d matches in stdin\n' "$matches"
  [[ "$matches" -eq 0 ]]
  exit
fi

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"
load_patterns

manifest_scan=()
shopt -s nullglob
for manifest in web/features/*/leak_scan_files.txt; do
  while IFS= read -r line || [[ -n "$line" ]]; do
    [[ -z "$line" ]] || manifest_scan+=("$line")
  done < "$manifest"
done
shopt -u nullglob

host_files=()
builtin_files=()
if [[ $# -eq 0 ]]; then
  while IFS= read -r -d '' file; do host_files+=("$file"); done < <(git ls-files -z)
  while IFS= read -r -d '' file; do builtin_files+=("$file"); done < <(find skills prompts -type f -name '*.md' -print0)
  for file in "${manifest_scan[@]}"; do
    [[ ! -f "$file" ]] || builtin_files+=("$file")
  done
else
  host_files=("$@")
  for input in "$@"; do
    rel=${input#./}
    rel=${rel#"$repo_root"/}
    for scan_file in "${manifest_scan[@]}"; do
      if [[ "$rel" == "$scan_file" ]]; then
        builtin_files+=("$input")
        continue 2
      fi
    done
    [[ "$input" == *.md ]] || continue
    if [[ "$input" = /* ]]; then
      case "$input" in
        "$repo_root"/skills/*.md|"$repo_root"/prompts/*.md) builtin_files+=("$input") ;;
        "$repo_root"/*) ;;
        *) builtin_files+=("$input") ;;
      esac
    else
      case "$rel" in skills/*.md|prompts/*.md) builtin_files+=("$input") ;; esac
    fi
  done
fi

read_file() {
  if [[ ${LEAK_SCAN_STAGED:-0} == 1 ]]; then
    git show ":${1#./}"
  else
    cat -- "$1"
  fi
}

matches=0
for file in "${builtin_files[@]}"; do
  (( host_patterns_only )) && break
  read_file "$file" > "$tmp_dir/content"
  if built_in_matches "$tmp_dir/content" "$tmp_dir/matches"; then
    printf 'Built-in pattern matches in %s:\n' "$file"
    cat "$tmp_dir/matches"
    matches=$((matches + 1))
  else
    status=$?
    [[ "$status" -eq 1 ]] || exit "$status"
  fi
  if feishu_matches "$tmp_dir/content" "$tmp_dir/matches"; then
    printf 'Built-in pattern matches in %s:\n' "$file"
    cat "$tmp_dir/matches"
    matches=$((matches + 1))
  else
    status=$?
    [[ "$status" -eq 1 ]] || exit "$status"
  fi
done

if [[ -s "$tmp_patterns" ]]; then
  for file in "${host_files[@]}"; do
    read_file "$file" > "$tmp_dir/content"
    if [[ "$file" == *.gz ]]; then
      if ! gzip -cd "$tmp_dir/content" > "$tmp_dir/uncompressed"; then
        printf 'cannot decompress %s for the host pattern scan\n' "$file" >&2
        exit 2
      fi
      scan="$tmp_dir/uncompressed"
    else
      scan="$tmp_dir/content"
    fi
    if grep -aiEq -f "$tmp_patterns" "$scan"; then
      printf 'Host pattern matches in %s (patterns: %s)\n' "$file" "$extra_patterns_file"
      matches=$((matches + 1))
    else
      status=$?
      [[ "$status" -eq 1 ]] || exit "$status"
    fi
  done
fi
printf 'Summary: %d files with matches\n' "$matches"
[[ "$matches" -eq 0 ]]
