# The kit's reads of pull requests, all through GitHub's REST API (`gh api`). `gh pr view` and `gh pr list` are GraphQL
# calls, and the GraphQL quota that every agent of the host shares can run out while the REST quota has room. Sourced:
# the file defines functions and constants and runs nothing.
#
# A repository is HOST/OWNER/REPO or OWNER/REPO, and every call names it in its endpoint path. A failed read returns
# non-zero with gh's own message on stderr, so a caller never takes a failure as "no pull request". A list read takes
# every page.

# The command that runs before gh, such as `timeout`. A caller sets a local array of this name to bound its reads.
github_gh_prefix=()

# The state that `gh pr view` prints (OPEN, CLOSED or MERGED), from a REST pull request: REST reads a merged one as
# `closed` with `merged_at`.
PULL_STATE_JQ='(if .merged_at then "MERGED" else (.state | ascii_upcase) end)'
# The merge commit of a merged pull request, else empty: REST's merge_commit_sha holds a test merge while it is open.
PULL_MERGE_COMMIT_JQ='(if .merged_at then .merge_commit_sha // "" else "" end)'

# github_api <repo> <path below repos/OWNER/REPO, empty for the repository itself> [gh api args...]
github_api() {
  local repo=$1 path=$2
  local -a host=()
  shift 2
  if [[ $repo == */*/* ]]; then
    host=(--hostname "${repo%%/*}")
    repo=${repo#*/}
  fi
  "${github_gh_prefix[@]}" gh api "${host[@]}" "repos/$repo${path:+/$path}" "$@"
}

# pull_head <repo> <branch>: the `head=` value of the pull list for a branch of the repository itself. GitHub ignores the
# filter when it names no owner. A branch that already reads `<owner>:<branch>` keeps its owner.
pull_head() {
  local owner=${1%/*}
  if [[ $2 == *:* ]]; then
    printf '%s\n' "$2"
  else
    printf '%s:%s\n' "${owner##*/}" "$2"
  fi
}

# pull_locate <selector> <repo>: print `<repo> <number>` of the pull request that a number, a URL or a head branch names,
# as `gh pr view` resolves it: a URL names its own repository, and a branch names its open pull request, else its newest
# one. The default branch names only an open one.
pull_locate() {
  local selector=$1 repo=$2 listing found default_branch
  if [[ $selector =~ ^#?([0-9]+)$ ]]; then
    printf '%s %s\n' "$repo" "${BASH_REMATCH[1]}"
    return 0
  fi
  if [[ $selector =~ ^https?://([^/]+)/([^/]+/[^/]+)/pull/([0-9]+)([/?#].*)?$ ]]; then
    printf '%s/%s %s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}"
    return 0
  fi
  # -X GET sends each -f field as a query parameter, URL-encoded by gh.
  listing=$(github_api "$repo" pulls -X GET -f state=all -f "head=$(pull_head "$repo" "$selector")" -f per_page=100 \
    --paginate --jq '.[] | "\(.state) \(.number)"') || return 1
  found=$(awk '$1 == "open" { print $2; exit }' <<<"$listing")
  if [[ -z $found && -n $listing ]]; then
    default_branch=$(github_api "$repo" '' --jq .default_branch) || return 1
    if [[ $selector != "$default_branch" ]]; then
      found=$(awk 'NR == 1 { print $2 }' <<<"$listing")
    fi
  fi
  if [[ -z $found ]]; then
    printf 'no pull requests found for branch "%s"\n' "$selector" >&2
    return 1
  fi
  printf '%s %s\n' "$repo" "$found"
}

# pull_read <selector> <repo> <jq filter>: print the filter's result on the pull request's REST object.
pull_read() {
  local located repo number
  located=$(pull_locate "$1" "$2") || return 1
  read -r repo number <<<"$located"
  github_api "$repo" "pulls/$number" --jq "$3"
}

# pull_comment_starting <selector> <repo> <prefix>: print the body of the pull request's newest comment that starts with
# the prefix, or an empty line when none does.
pull_comment_starting() {
  local located repo number bodies
  located=$(pull_locate "$1" "$2") || return 1
  read -r repo number <<<"$located"
  # The filter runs on each page by itself, so each match prints as one JSON line and the last line is the newest.
  bodies=$(github_api "$repo" "issues/$number/comments?per_page=100" --paginate \
    --jq ".[] | .body // \"\" | select(startswith(\"$3\")) | @json") || return 1
  if [[ -z $bodies ]]; then
    printf '\n'
    return 0
  fi
  tail -n 1 <<<"$bodies" | jq -r .
}

# pull_list_open <repo>: print `number<TAB>head branch<TAB>draft<TAB>update time` for each open pull request, newest
# first.
pull_list_open() {
  github_api "$1" pulls -X GET -f state=open -f per_page=100 --paginate \
    --jq '.[] | [.number, .head.ref, .draft, .updated_at] | @tsv'
}

# pull_list_merged <repo> <branch>: print `number<TAB>merge time` for each merged pull request whose head is the branch,
# newest first. A pull request closed without a merge carries no merged_at and is left out.
pull_list_merged() {
  github_api "$1" pulls -X GET -f state=closed -f "head=$(pull_head "$1" "$2")" -f per_page=100 --paginate \
    --jq '.[] | select(.merged_at) | [.number, .merged_at] | @tsv'
}
