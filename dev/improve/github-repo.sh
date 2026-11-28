# The GitHub repository of a round, for the kit's gh calls. Sourced by remote-launch.sh, inflight-files.sh,
# remote-runner.sh and github-post.sh: the launcher parses the repository once, and the round and the merge outside a
# round read the file it wrote.
#
# The round's repository is its `repository` fact: the launch directory's `repository` file, which holds the
# HOST/OWNER/REPO that the launcher's configured origin names. A merge outside a round reads the copy that the runner
# kept in the evidence directory.

# parse_github_origin <origin URL>: set gh_hostname, gh_repository_path (OWNER/REPO) and gh_repository (HOST/OWNER/REPO,
# the form that `gh --repo` takes), and return 0. A URL that names no GitHub repository returns 1.
# The URL is read as configured, because `git remote get-url` expands a url.*.insteadOf mirror to a path that names no
# GitHub repository.
parse_github_origin() {
  local origin=$1 authority path
  case $origin in
    https://*/* | http://*/* | ssh://*/* | git://*/*)
      authority=${origin#*://}
      [[ $authority == */* ]] || return 1
      gh_hostname=${authority%%/*}
      gh_hostname=${gh_hostname##*@}
      path=${authority#*/}
      ;;
    *@*:*)
      gh_hostname=${origin%%:*}
      gh_hostname=${gh_hostname##*@}
      path=${origin#*:}
      ;;
    *)
      return 1
      ;;
  esac

  path=${path%.git}
  [[ $gh_hostname =~ ^[A-Za-z0-9.-]+$ ]] || return 1
  [[ $path =~ ^([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)$ ]] || return 1
  gh_repository_path="${BASH_REMATCH[1]}/${BASH_REMATCH[2]}"
  gh_repository="$gh_hostname/$gh_repository_path"
}

# read_round_repository <repository file>: set gh_repository from the file's HOST/OWNER/REPO line, and return 0. A file
# that is unreadable or holds no such line returns 1.
read_round_repository() {
  local repository
  [[ -r $1 ]] || return 1
  repository=$(<"$1") || return 1
  [[ $repository =~ ^[A-Za-z0-9.-]+/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || return 1
  gh_repository=$repository
}

# round_repository <subcommand> <facts dir>: print the round's repository, which the repository fact in the facts
# directory names. Without a facts directory, or with a fact that cannot be read, it prints the cause on stderr and
# returns 1, so the caller refuses before any call and sends nothing. A call that names --repo does not call it.
round_repository() {
  local subcommand=$1 facts=$2
  if [[ -z $facts ]]; then
    printf 'Refused %s: no round names the repository (IMPROVE_LAUNCH_DIR is unset, and no evidence directory was ' \
      "$subcommand" >&2
    printf 'given); name it with --repo; nothing was sent.\n' >&2
    return 1
  fi
  read_round_repository "$facts/repository" || {
    printf 'Refused %s: cannot read the round repository from %s; nothing was sent.\n' \
      "$subcommand" "$facts/repository" >&2
    return 1
  }
  printf '%s\n' "$gh_repository"
}
