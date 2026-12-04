# The cron prompt gate of the release switch: scripts/switch-server.sh sources this file, as it sources the other
# scripts/switch/ helpers. The cron loader reads each task's prompt_file when it loads the file, and it resolves a
# relative pointer against the runtime clone. A file whose prompt the target commit lacks therefore fails to load once
# the switch moves the clone (LESSONS 2026-07-29 and 2026-09-03). The preflight runs this gate before the old server
# stops.
#
#   check_cron_prompts CRON_DIR CLONE COMMIT   the prompt files that resolve into CLONE and that COMMIT lacks

# check_cron_prompts CRON_DIR CLONE COMMIT: checks the prompt_file of each `*.yaml` in CRON_DIR, the task's own and each
# step's, against COMMIT. A pointer that resolves into CLONE must be a file of COMMIT. Prints one line per missing file,
# as "<task file>: prompt_file <path> is not in <commit>", and returns 1 when it prints any. A pointer outside CLONE is
# read from disk by the loader, not from a commit, so it is not checked. A CRON_DIR that does not exist holds no task.
check_cron_prompts() {
  local dir=$1 clone=$2 commit=$3 file pointer path status=0
  [ -d "$dir" ] || return 0
  for file in "$dir"/*.yaml; do
    [ -f "$file" ] || continue
    while IFS= read -r pointer; do
      path="$(repo_path_of_pointer "$pointer" "$clone")" || continue
      git -C "$clone" cat-file -e "$commit:$path" 2> /dev/null \
        || { printf '%s: prompt_file %s is not in %s\n' "$(basename "$file")" "$path" "$commit"; status=1; }
    done < <(prompt_file_pointers "$file")
  done
  return "$status"
}

# prompt_file_pointers FILE: the value of each `prompt_file:` line in FILE, the task's own and a step's (a `- ` item or
# an indented key), unquoted and without a trailing comment. A file with none prints nothing.
prompt_file_pointers() {
  sed -n -E 's/^[[:space:]]*(-[[:space:]]+)?prompt_file:[[:space:]]*//p' "$1" \
    | tr -d "'\"" | sed -E -e 's/[[:space:]]+#.*$//' -e 's/[[:space:]]+$//' | grep -v '^$' || true
}

# repo_path_of_pointer POINTER CLONE: the path inside CLONE that POINTER names, as git spells it. A `~/` pointer expands
# to HOME, as the loader expands it. Returns 1 when POINTER is empty or resolves outside CLONE.
repo_path_of_pointer() {
  local pointer=$1 clone=$2
  [ -n "$pointer" ] || return 1
  case $pointer in
    "~/"*) pointer="$HOME/${pointer#"~/"}" ;;
  esac
  case $pointer in
    /*)
      case $pointer in
        "$clone"/*) pointer=${pointer#"$clone"/} ;;
        *) return 1 ;;
      esac
      ;;
  esac
  printf '%s\n' "${pointer#./}"
}
