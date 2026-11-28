# The source record of a serve side's server binary, and the side check that reads it.
#
# A binary's record is the commit its build ran from: the file <binary>.source-commit beside the binary, one full sha,
# which dev/improve/side-build.sh writes. A binary holds no commit of its own (the server reads its sha at run time from
# git), so the record is the only place the round can read the tree a binary was built from.
#
# side_binary_check passes a serve side whose binary was built from the side's commit, and a binary built from another
# commit whose diff to the side's commit touches no file that the binary embeds. The embedded files come from
# dev/improve/embedded-files.mjs, which reads them from the commits. Every other case is refused before the side takes
# the lock or starts its trial, and the refusal names the files and the remedy.
#
# This file defines functions only. A caller sources it.

# side_binary_refuse <reason...>: print the refusal on stderr and return 1.
side_binary_refuse() {
  printf 'improve trial side: %s\n' "$*" >&2
  return 1
}

# side_binary_record_write <binary> <commit>: write the record of a binary built from <commit>.
side_binary_record_write() {
  printf '%s\n' "$2" >"$1.source-commit"
}

# side_binary_check <commit> <binary>: pass when the binary's record names <commit>, or names another commit whose diff
# to <commit> touches no file that either commit embeds. The commits are read from the checkout that holds the current
# directory, which is the round clone. The check refuses, and returns 1, when the record is missing or malformed, when a
# commit is missing from the checkout, or when the diff touches an embedded file.
side_binary_check() {
  local commit=$1 binary=$2 kit record built repo changed embedded touched
  kit=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  record="$binary.source-commit"
  if [[ ! -f $record ]]; then
    side_binary_refuse "cannot read the source commit of $binary: $record is missing. Build the binary with" \
      "$kit/side-build.sh build $commit <dir>, which records it beside the binary."
    return 1
  fi
  if ! IFS= read -r built <"$record"; then
    side_binary_refuse "cannot read the source commit record $record"
    return 1
  fi
  if [[ ! $built =~ ^[0-9a-f]{40}$ ]]; then
    side_binary_refuse "the source commit record $record holds no full sha: $built"
    return 1
  fi
  # A binary built from the side's own commit is that tree, so no diff and no checkout read is needed.
  [[ $built == "$commit" ]] && return 0
  if ! repo=$(git rev-parse --show-toplevel); then
    side_binary_refuse "the current directory is no checkout, so the commits of $binary cannot be read"
    return 1
  fi
  if ! git -C "$repo" cat-file -e "$built^{commit}" 2>/dev/null; then
    side_binary_refuse "the source commit $built of $binary is not in the checkout $repo"
    return 1
  fi
  if ! git -C "$repo" cat-file -e "$commit^{commit}" 2>/dev/null; then
    side_binary_refuse "the side's commit $commit is not in the checkout $repo"
    return 1
  fi
  if ! changed=$(git -C "$repo" diff --name-only --no-renames "$built" "$commit"); then
    side_binary_refuse "cannot diff $built..$commit in $repo"
    return 1
  fi
  if ! embedded=$(node "$kit/embedded-files.mjs" "$repo" "$built" "$commit"); then
    side_binary_refuse "cannot read the files that the server binary embeds at $built and $commit"
    return 1
  fi
  touched=$(awk 'NR == FNR { embedded[$0]; next } $0 in embedded' \
    <(printf '%s\n' "$embedded") <(printf '%s\n' "$changed"))
  if [[ -n $touched ]]; then
    side_binary_refuse "the server binary $binary was built from $built, not from $commit, and the diff between" \
      "them touches files that the server binary embeds: ${touched//$'\n'/, }. Build the server from the branch with" \
      "$kit/side-build.sh build $commit <dir>, and serve that binary."
    return 1
  fi
  return 0
}
