# The per-commit bin of the runner's round tools: the gh shim, the two leak-check files, the kit, and the skills/ tree
# of one commit. The kit is the dev/, scripts/release/ and web/tests/lib/ trees, scripts/home-paths.sh,
# scripts/login_cookie.js and web/tests/for_you_rule.json: dev/ scripts import or source the files outside dev/. A round runs from its commit's
# bin, so a later round must not change a part that a live round runs. install_commit_bin installs only the parts the
# bin lacks, and it never removes or replaces a part that exists. remote-runner.sh sources this file from the launch
# directory and calls install_commit_bin from ensure_cli, under the runner's build lock.
#
# Sourced, not run: this file defines functions and runs nothing. It relies on the runner's fail() and RUNNER_ROOT.

# install_commit_bin <commit> <commit bin> <origin>: install each part of the commit's bin that is missing. The commit is
# fetched from the origin only when at least one part is missing, so a complete bin needs no fetch. The caller makes the
# bin's directory first.
install_commit_bin() {
  local commit=$1 commit_bin=$2 origin=$3
  local checkout="$RUNNER_ROOT/charlie-bot"
  if [[ -f $commit_bin/gh && -f $commit_bin/check-skills-host-leak.sh && -f $commit_bin/leak-patterns.sh \
    && -d $commit_bin/kit/dev && -d $commit_bin/kit/scripts/release && -f $commit_bin/kit/scripts/home-paths.sh \
    && -f $commit_bin/kit/scripts/login_cookie.js && -d $commit_bin/kit/web/tests/lib \
    && -f $commit_bin/kit/web/tests/for_you_rule.json && -d $commit_bin/skills ]]; then
    return 0
  fi
  ensure_runner_checkout "$origin"
  git -C "$checkout" fetch --quiet "$origin" "$commit" \
    || fail 1 "cannot fetch commit $commit from the launcher's origin into $checkout"
  [[ -f $commit_bin/gh ]] || install_commit_file "$commit" dev/improve/gh-shim.sh "$commit_bin/gh" 755
  [[ -f $commit_bin/check-skills-host-leak.sh ]] \
    || install_commit_file "$commit" dev/check-skills-host-leak.sh "$commit_bin/check-skills-host-leak.sh" 755
  [[ -f $commit_bin/leak-patterns.sh ]] \
    || install_commit_file "$commit" dev/leak-patterns.sh "$commit_bin/leak-patterns.sh" 644
  [[ -d $commit_bin/kit/dev ]] || install_commit_tree "$commit" dev "$commit_bin/kit/dev"
  [[ -d $commit_bin/kit/scripts/release ]] \
    || install_commit_tree "$commit" scripts/release "$commit_bin/kit/scripts/release"
  # Each single file comes after the tree that creates its directory: install_commit_file stages its copy there.
  [[ -f $commit_bin/kit/scripts/home-paths.sh ]] \
    || install_commit_file "$commit" scripts/home-paths.sh "$commit_bin/kit/scripts/home-paths.sh" 644
  [[ -f $commit_bin/kit/scripts/login_cookie.js ]] \
    || install_commit_file "$commit" scripts/login_cookie.js "$commit_bin/kit/scripts/login_cookie.js" 644
  [[ -d $commit_bin/kit/web/tests/lib ]] \
    || install_commit_tree "$commit" web/tests/lib "$commit_bin/kit/web/tests/lib"
  [[ -f $commit_bin/kit/web/tests/for_you_rule.json ]] \
    || install_commit_file "$commit" web/tests/for_you_rule.json "$commit_bin/kit/web/tests/for_you_rule.json" 644
  [[ -d $commit_bin/skills ]] || install_commit_tree "$commit" skills "$commit_bin/skills"
}

# The runner's checkout, cloned from the origin on the first use. The checkout only builds the round tools and supplies
# the commit objects that the install reads.
ensure_runner_checkout() {  # <origin>
  if [[ ! -d $RUNNER_ROOT/charlie-bot/.git ]]; then
    git -C "$RUNNER_ROOT" clone --quiet -- "$1" "$RUNNER_ROOT/charlie-bot" \
      || fail 1 "cannot clone the runner's checkout: $RUNNER_ROOT/charlie-bot"
  fi
}

# Copy one file of a commit into the commit's tool directory. The file is read from the commit's objects, so the runner's
# checkout keeps its own state. The copy is staged beside its destination and renamed over it. The caller installs a
# file only when it is absent.
install_commit_file() {  # <commit> <path in the commit> <destination> <mode>
  local staged
  staged=$(mktemp -- "$3.XXXXXXXX") || fail 1 "cannot make a staged copy beside $3"
  git -C "$RUNNER_ROOT/charlie-bot" show "$1:$2" > "$staged" \
    && chmod "$4" -- "$staged" && mv -f -- "$staged" "$3" \
    || { rm -f -- "$staged"; fail 1 "cannot install $2 of commit $1 as $3"; }
}

# Copy one directory tree of a commit to a destination, read from the commit's objects. The tree is staged beside its
# destination and renamed into place, so an interrupted copy never passes for a finished tree. The caller installs a tree
# only when its destination is absent: the rename refuses a non-empty directory, and nothing here removes one.
install_commit_tree() {  # <commit> <directory in the commit> <destination>
  local staged
  mkdir -p -- "$(dirname -- "$3")" || fail 1 "cannot make the directory of $3"
  staged=$(mktemp -d -- "$(dirname -- "$3")/.tree.XXXXXXXX") || fail 1 "cannot make a staged copy beside $3"
  git -C "$RUNNER_ROOT/charlie-bot" archive --format=tar "$1" "$2" | tar -x -C "$staged" \
    && mv -T -- "$staged/$2" "$3" \
    || { rm -rf -- "$staged"; fail 1 "cannot install $2 of commit $1 as $3"; }
  rm -rf -- "$staged"
}
