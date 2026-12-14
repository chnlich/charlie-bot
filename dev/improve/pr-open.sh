# pr_must_be_open <selector> <repo>: refuses unless GitHub reads the pull request as OPEN now. github-post.sh pr-merge
# calls it right before its merge request, after the landing queue turn and the main-movement gate, so a pull request
# that closed while the call waited is refused. The merge request itself does not refuse a closed pull request: PR 6820
# closed at 00:13:52Z and was squash-merged at 00:33:00Z, with no reopen on its timeline.
pr_must_be_open() {
  local state
  state=$(gh pr view "$1" --repo "$2" --json state --jq .state) || {
    printf 'Cannot read the state of PR %s; nothing was merged.\n' "$1" >&2
    return 2
  }
  [[ -n $state ]] || {
    printf 'Cannot read the state of PR %s; nothing was merged.\n' "$1" >&2
    return 2
  }
  [[ $state == OPEN ]] || {
    printf 'PR %s is %s, not open: nothing was merged.\n' "$1" "$state" >&2
    return 2
  }
}
