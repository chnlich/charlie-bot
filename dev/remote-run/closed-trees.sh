#!/usr/bin/env bash
# The sweep's immediate-removal rule: a build host tree whose task is closed or whose local root is gone goes through
# the gone rule, unless it holds an untracked or uncommitted file that exists nowhere else in its local root.
#
# Sourced by run.sh after common.sh. The local root's closures come from `charliebot closed-task-roots`. The listings of
# the trees take one build host call for all of them. Each regular file of a tree whose local root exists is compared
# with that root by content hash; a tree whose local root is gone is only checked for any entry, with no hashing.

REMOTE_RUN_CLOSED_ROOTS=''
REMOTE_RUN_ENTRY_LISTING_DIGEST=''
REMOTE_RUN_KEEP_REASON=''
# The listing block of each tree that the sweep checks, by tree name, as read by remote_run_list_trees.
declare -A REMOTE_RUN_LISTINGS=()

# The build host script that lists the untracked and uncommitted entries of each tree it is given. It runs under
# `bash -s` with a kind and a tree path for each tree as its arguments: live when the tree's local root exists, gone when
# it does not. For each tree it prints a header "T <base64 tree name>", then one line per entry:
#   H <sha256> <base64 path>   a regular file of a live tree, with its content hash
#   U - <base64 path>          a symlink or other entry that cannot be hashed, or any entry of a gone tree; it is kept
#   E - <base64 message>       the tree cannot be listed; it is kept
#   C - <empty>                the listing is complete; a listing without it is kept
# A deleted entry has nothing left to keep and prints nothing. Paths travel base64-encoded, so a newline in a file name
# cannot split a line. Each tree runs in a subshell, so its exits end only its own listing.
REMOTE_RUN_ENTRY_LISTING_SCRIPT=$(cat <<'EOF'
list_tree() {
  local kind=$1 tree=$2 list entry code path sum
  emit() {
    printf '%s %s %s\n' "$1" "$2" "$(printf '%s' "$3" | base64 -w0)"
  }
  cd -- "$tree" 2>/dev/null || { emit E - 'cannot enter the tree'; return 0; }
  if [[ ! -e .git && ! -L .git ]]; then
    emit E - 'the tree has no git repository'
    return 0
  fi
  list=$(mktemp) || { emit E - 'cannot create a listing file'; return 0; }
  trap 'rm -f -- "$list"' EXIT
  if ! GIT_OPTIONAL_LOCKS=0 git status --porcelain -z --untracked-files=all --no-renames >"$list"; then
    emit E - 'git status failed'
    return 0
  fi
  while IFS= read -r -d '' entry; do
    code=${entry:0:2}
    path=${entry:3}
    [[ $code == *D* ]] && continue
    if [[ $kind == gone ]] || [[ -L $path ]] || { [[ -e $path ]] && [[ ! -f $path ]]; }; then
      emit U - "$path"
    elif sum=$(sha256sum <"$path"); then
      emit H "${sum%% *}" "$path"
    else
      emit U - "$path"
    fi
  done <"$list"
  emit C - ''
}
while (( $# >= 2 )); do
  kind=$1 tree=$2
  shift 2
  printf 'T %s\n' "$(printf '%s' "${tree##*/}" | base64 -w0)"
  (list_tree "$kind" "$tree")
done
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

# The build host command that lists the trees given after the base in $1, in one call, as pairs of a kind (live or gone)
# and a tree name. The trees are under the base's trees directory, and the base is the literal $HOME path that the
# remote shell expands.
remote_run_tree_listing_command() {
  local base=$1 kind name args='' encoded_script
  shift
  while (( $# >= 2 )); do
    kind=$1 name=$2
    shift 2
    args+=" $kind \"$base/trees/$name\""
  done
  encoded_script=$(printf '%s' "$REMOTE_RUN_ENTRY_LISTING_SCRIPT" | base64 -w0)
  printf "printf '%%s' '%s' | base64 -d | bash -s --%s" "$encoded_script" "$args"
}

# Reads the listings of the named trees under the base in $1, in one build host call, into REMOTE_RUN_LISTINGS by tree
# name. Each tree is given as its kind and its name, as remote_run_tree_listing_command takes them. A failed call returns
# its status, and the caller stops the sweep with it.
remote_run_list_trees() {
  local base=$1 status name='' line block='' encoded
  shift
  REMOTE_RUN_LISTINGS=()
  if remote_run_capture "$(remote_run_tree_listing_command "$base" "$@")"; then
    :
  else
    status=$?
    printf 'sweep: cannot list the build host trees (status %s): %s\n' "$status" "$REMOTE_RUN_OUTPUT" >&2
    return "$status"
  fi
  while IFS= read -r line; do
    if [[ "$line" == 'T '* ]]; then
      if [[ -n "$name" ]]; then
        REMOTE_RUN_LISTINGS[$name]=$block
      fi
      encoded=${line#T }
      name=$(printf '%s' "$encoded" | base64 -d)
      block=''
    else
      block+="$line"$'\n'
    fi
  done <<< "$REMOTE_RUN_OUTPUT"
  if [[ -n "$name" ]]; then
    REMOTE_RUN_LISTINGS[$name]=$block
  fi
}

# Sets REMOTE_RUN_KEEP_REASON to why an immediately removable tree must stay, or to nothing when every untracked or
# uncommitted entry of the tree has an identical copy in the local root $2. The tree is $1 by name, its root state is $3
# (live or gone, as its listing was read), and its listing must have been read by remote_run_list_trees. Sets
# REMOTE_RUN_ENTRY_LISTING_DIGEST to the digest of that listing.
remote_run_tree_keep_reason() {
  local tree_name=$1 local_root=$2 root_state=$3 kind hash encoded path message='' names name complete=0 listing_sum
  local block reason_prefix='its task is closed'
  local -a unique=()
  local -a quoted=()
  REMOTE_RUN_KEEP_REASON=''
  if [[ ! -v "REMOTE_RUN_LISTINGS[$tree_name]" ]]; then
    printf 'sweep: no listing was read for build host tree %s\n' "$tree_name" >&2
    return 2
  fi
  if [[ "$root_state" == gone ]]; then
    reason_prefix='its recorded local directory is gone'
  fi
  block=${REMOTE_RUN_LISTINGS[$tree_name]}
  listing_sum=$(printf '%s' "${block%$'\n'}" | sha256sum) || return 2
  REMOTE_RUN_ENTRY_LISTING_DIGEST=${listing_sum%% *}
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
  done <<< "$block"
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
