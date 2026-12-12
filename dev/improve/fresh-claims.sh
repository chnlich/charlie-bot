#!/usr/bin/env bash
# The one owner of the in-flight list that a call outside a round checks its claims against. A merge
# (merge-outside-round-fresh.sh) and a pull request's creation (create-outside-round-fresh.sh) both build the list here,
# at call time, on the host that holds the task worktrees, and both send it to the round host as a claim directory:
#
#   inflight-files.txt     the list that dev/improve/inflight-files.sh prints
#   local-only/            the packs of the list's local-only commits
#   inflight-files.record  the list's sha256 and build time
#   repository             this checkout's GitHub repository, HOST/OWNER/REPO
#
# The round host checks the record before a claim check reads the list (fresh_claims_verify). No call falls back to the
# round's launch list: a list that cannot be built stops the call with the builder's error, and nothing is sent.
#
# Sourced, the file defines the functions below and runs nothing. Each function names its reason on stderr, with the
# entry's name, and returns non-zero; the entry exits with that status.

source "$(dirname -- "${BASH_SOURCE[0]}")/github-repo.sh"

# The ssh form of the round launch (remote-launch.sh): no tty, no prompt, and a bounded connect.
readonly FRESH_CLAIMS_SSH=(ssh -T -o BatchMode=yes -o ConnectTimeout=10)

# fresh_claims_check_kit <host> <revision> <entry>: return 0 when the round host holds the kit of <revision>, which
# holds its entry script <entry> under ~/improve/runner/bin/<revision>/kit/dev/improve. A missing kit returns 2 and
# names the revision: a round launch at that revision installs it, and the launch fetches the revision from origin, so
# a revision that origin lacks waits for its push. An ssh failure returns 1.
fresh_claims_check_kit() {
  local host=$1 revision=$2 entry=$3 status
  local kit_path="\$HOME/improve/runner/bin/$revision/kit/dev/improve/$entry"
  set +e
  "${FRESH_CLAIMS_SSH[@]}" -n "$host" "test -x \"$kit_path\""
  status=$?
  set -e
  case $status in
    0) return 0 ;;
    1)
      printf '%s: the round host has no kit for revision %s (its %s is missing); ' "${0##*/}" "$revision" "$entry" >&2
      printf 'a round launch at that revision installs it, and the launch fetches the revision from origin, ' >&2
      printf 'so push it first\n' >&2
      return 2
      ;;
    *)
      printf '%s: cannot check the kit of revision %s on %s (ssh status %s)\n' \
        "${0##*/}" "$revision" "$host" "$status" >&2
      return 1
      ;;
  esac
}

# fresh_claims_build <dev/improve dir> <direction> <claim dir>: build the list of <direction> at call time into the
# claim directory, which must exist: the list with its local-only packs, the record of its sha256 and build time, and
# the repository of this checkout's origin. The list is built by the kit beside this file, from the checkout that holds
# the worktrees. The builder's own error passes through. Return 1 when any part cannot be made.
fresh_claims_build() {
  local kit=$1 direction=$2 dir=$3 configured_origin
  mkdir -- "$dir/local-only"
  if ! INFLIGHT_LOCAL_ONLY_DIR="$dir/local-only" "$kit/inflight-files.sh" "improve/$direction/" \
    > "$dir/inflight-files.txt"; then
    return 1
  fi
  printf 'sha256 %s\nbuilt %s\n' "$(sha256sum -- "$dir/inflight-files.txt" | cut -d' ' -f1)" \
    "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$dir/inflight-files.record"
  configured_origin=$(git -C "$kit/../.." config --get remote.origin.url) || {
    printf '%s: this checkout has no configured origin, so the claim directory names no repository\n' \
      "${0##*/}" >&2
    return 1
  }
  parse_github_origin "$configured_origin" || {
    printf "%s: this checkout's origin names no GitHub repository, so the claim directory names no repository\n" \
      "${0##*/}" >&2
    return 1
  }
  printf '%s\n' "$gh_repository" > "$dir/repository"
}

# fresh_claims_send <host> <claim dir> <remote command>: send the claim directory to the round host in one ssh call, and
# run the remote command there, in the call's stdin and stdout. The call's exit status is returned, so 255 names an ssh
# failure that may have sent the remote command.
fresh_claims_send() {
  local host=$1 dir=$2 remote=$3 status
  set +e
  tar -C "$dir" -cf - . | "${FRESH_CLAIMS_SSH[@]}" "$host" "$remote"
  status=${PIPESTATUS[1]}
  set -e
  return "$status"
}

# fresh_claims_verify <claim dir>: on the round host, check that the claim directory holds the list, its record and the
# repository, and that the record names the list's sha256 and build time. Set fresh_claims_sha and fresh_claims_built to
# those values for the caller's readback. Return 1 with the reason named when a part is missing or the record names
# another list.
fresh_claims_verify() {
  local dir=$1 fact recorded_sha
  for fact in inflight-files.txt inflight-files.record repository; do
    [[ -r $dir/$fact ]] || {
      printf '%s: the claim directory lacks %s\n' "${0##*/}" "$dir/$fact" >&2
      return 1
    }
  done
  recorded_sha=$(sed -n 's/^sha256 //p' "$dir/inflight-files.record")
  fresh_claims_built=$(sed -n 's/^built //p' "$dir/inflight-files.record")
  fresh_claims_sha=$(sha256sum -- "$dir/inflight-files.txt" | cut -d' ' -f1)
  [[ -n $recorded_sha && $recorded_sha == "$fresh_claims_sha" && -n $fresh_claims_built ]] || {
    printf '%s: %s does not name the sha256 and build time of the claim list\n' \
      "${0##*/}" "$dir/inflight-files.record" >&2
    return 1
  }
}
