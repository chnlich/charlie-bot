#!/usr/bin/env bash
# The sweep's immediate-removal rule: a build host tree whose task is closed or whose local root is gone goes through
# the gone rule, unless it holds an untracked or uncommitted file that exists nowhere else in its local root.
#
# Sourced by run.sh after common.sh. The local root's closures come from `charliebot closed-task-roots`; the listing of
# a tree's entries comes from the build host, and each regular file is compared with the local root by content hash.

REMOTE_RUN_CLOSED_ROOTS=''
REMOTE_RUN_ENTRY_LISTING_DIGEST=''
REMOTE_RUN_KEEP_REASON=''

# The build host script that lists one tree's untracked and uncommitted entries. It runs under `bash -s` with the tree
# path as its argument and prints one line per entry:
#   H <sha256> <base64 path>   a regular file, with its content hash
#   U - <base64 path>          a symlink or other entry that cannot be hashed; it is kept
#   E - <base64 message>       the tree cannot be listed; it is kept
#   C - <empty>                the listing is complete; a listing without it is kept
# A deleted entry has nothing left to keep and prints nothing. Paths travel base64-encoded, so a newline in a file name
# cannot split a line.
REMOTE_RUN_ENTRY_LISTING_SCRIPT=$(cat <<'EOF'
tree=$1
emit() {
  printf '%s %s %s\n' "$1" "$2" "$(printf '%s' "$3" | base64 -w0)"
}
cd -- "$tree" 2>/dev/null || { emit E - 'cannot enter the tree'; exit 0; }
if [[ ! -e .git && ! -L .git ]]; then
  emit E - 'the tree has no git repository'
  exit 0
fi
list=$(mktemp) || { emit E - 'cannot create a listing file'; exit 0; }
trap 'rm -f -- "$list"' EXIT
if ! GIT_OPTIONAL_LOCKS=0 git status --porcelain -z --untracked-files=all --no-renames >"$list"; then
  emit E - 'git status failed'
  exit 0
fi
while IFS= read -r -d '' entry; do
  code=${entry:0:2}
  path=${entry:3}
  [[ $code == *D* ]] && continue
  if [[ -L $path ]] || { [[ -e $path ]] && [[ ! -f $path ]]; }; then
    emit U - "$path"
  elif sum=$(sha256sum <"$path"); then
    emit H "${sum%% *}" "$path"
  else
    emit U - "$path"
  fi
done <"$list"
emit C - ''
EOF
)

# Reads the local roots whose task is closed into REMOTE_RUN_CLOSED_ROOTS, one per line. A failed read stops the run: a
# sweep without the closures would keep trees that it should remove.
remote_run_read_closed_roots() {
  if REMOTE_RUN_CLOSED_ROOTS=$(charliebot closed-task-roots); then
    :
  else
    local status=$?
    printf 'sweep: cannot read the closed task roots (status %s)\n' "$status" >&2
    return "$status"
  fi
}

# Whether the local root $1 is the root of a closed task.
remote_run_root_is_closed() {
  grep -Fxq -- "$1" <<< "$REMOTE_RUN_CLOSED_ROOTS"
}

# Whether the local root holds a regular file at $1 with the content hash $2.
remote_run_local_copy_matches() {
  local local_path=$1 hash=$2 local_sum
  [[ -f "$local_path" && ! -L "$local_path" ]] || return 1
  local_sum=$(sha256sum -- "$local_path") || return 1
  [[ "${local_sum%% *}" == "$hash" ]]
}

# Sets REMOTE_RUN_KEEP_REASON to why an immediately removable tree must stay, or to nothing when every untracked or
# uncommitted entry of the tree has an identical copy in the local root $2. The tree is $1 on the build host. A failed
# ssh call returns its status, and the caller stops the run with it.
remote_run_tree_keep_reason() {
  local tree_path=$1 local_root=$2 encoded_script kind hash encoded path message='' names name complete=0
  local reason_prefix='its task is closed'
  local listing_sum
  local -a unique=()
  local -a quoted=()
  REMOTE_RUN_KEEP_REASON=''
  if [[ ! -d "$local_root" ]]; then
    reason_prefix='its recorded local directory is gone'
  fi
  encoded_script=$(printf '%s' "$REMOTE_RUN_ENTRY_LISTING_SCRIPT" | base64 -w0)
  if remote_run_capture "printf '%s' '$encoded_script' | base64 -d | bash -s -- \"$tree_path\""; then
    :
  else
    local status=$?
    return "$status"
  fi
  if listing_sum=$(printf '%s' "$REMOTE_RUN_OUTPUT" | sha256sum); then
    REMOTE_RUN_ENTRY_LISTING_DIGEST=${listing_sum%% *}
  else
    local status=$?
    return "$status"
  fi
  if [[ ! "$REMOTE_RUN_ENTRY_LISTING_DIGEST" =~ ^[0-9a-f]{64}$ ]]; then
    printf 'sweep: the build host tree listing has an invalid digest: %q\n' "$REMOTE_RUN_ENTRY_LISTING_DIGEST" >&2
    return 2
  fi
  while read -r kind hash encoded; do
    [[ -n "$kind" ]] || continue
    path=$(printf '%s' "$encoded" | base64 -d; printf x)
    path=${path%x}
    case "$kind" in
      C) complete=1 ;;
      E) message=$path ;;
      U) unique+=("$path") ;;
      H) remote_run_local_copy_matches "$local_root/$path" "$hash" || unique+=("$path") ;;
      *)
        printf 'sweep: the build host tree listing has an unknown line kind: %q\n' "$kind" >&2
        return 2
        ;;
    esac
  done <<< "$REMOTE_RUN_OUTPUT"
  if [[ -z "$message" ]] && (( complete == 0 )); then
    message='the listing ended before its last line'
  fi
  if [[ -n "$message" ]]; then
    REMOTE_RUN_KEEP_REASON="$reason_prefix and its entries cannot be checked: $message"
  elif (( ${#unique[@]} > 0 )); then
    # Each name is shell-quoted, so a newline or a space in a file name cannot break the log line.
    for name in "${unique[@]:0:5}"; do
      quoted+=("$(printf '%q' "$name")")
    done
    names=$(IFS=', '; printf '%s' "${quoted[*]}")
    if (( ${#unique[@]} > 5 )); then
      names+=', ...'
    fi
    REMOTE_RUN_KEEP_REASON="$reason_prefix and it holds ${#unique[@]} untracked or uncommitted files that exist"
    REMOTE_RUN_KEEP_REASON+=" nowhere else: $names"
  fi
}
