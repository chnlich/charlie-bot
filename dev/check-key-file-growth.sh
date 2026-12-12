#!/usr/bin/env bash
# The key-file growth guard: fail when a diff adds more net lines than allowed to a key file. A key file is a tracked
# source file under rust/, web/, dev/ or scripts/ of KEY_FILE_LINES lines or more at HEAD. The source files are Rust,
# JavaScript, ES module and shell files. The guard measures each file's net growth as numstat added minus deleted,
# except a Rust file: formatter output is not new code, so the guard formats a Rust key file's base version with rustfmt
# under the configuration that HEAD applies to that file (its nearest rustfmt.toml, as rustfmt finds it) until a pass
# changes nothing, and counts only the growth that remains. CI runs it on
# each pull request with the base commit as the argument; run it by hand from anywhere inside the checkout:
# `dev/check-key-file-growth.sh <base-ref>`. With --self-test, it also proves on synthetic repositories that the guard
# passes a diff that keeps the rule and fails a diff that breaks it.
#
# The rule it enforces is `New code in its own module` in prompts/task_base.md. The guard counts lines, so it cannot
# tell whether a piece of code could stand as its own module; the reviewer judges that.
#
# Test code is out of scope: test directories and files whose names mark them as tests. Upstream release files under
# web/static/vendor/ are out of scope too: they are kept as published, and the rule covers only code we write.
set -euo pipefail
shopt -s inherit_errexit

# A file of this many lines or more at HEAD is a key file.
KEY_FILE_LINES=1000
# A key file may gain at most this many net lines in one diff.
MAX_NET_GROWTH=20
# The most rustfmt passes a file may take to stop changing. A file that still changes after them fails the guard.
RUSTFMT_MAX_PASSES=5

# Rewrite the file <file> with rustfmt under the configuration <config>, one pass at a time, until a pass changes
# nothing. Return 2 when rustfmt fails or the file still changes after RUSTFMT_MAX_PASSES passes.
format_to_fixed_point() {  # <config> <file>
  local config=$1 file=$2 pass next=$2.next
  for (( pass = 1; pass <= RUSTFMT_MAX_PASSES; pass++ )); do
    rustfmt --config-path "$config" --emit stdout < "$file" > "$next" || {
      printf 'rustfmt failed on %s\n' "$file" >&2
      return 2
    }
    if cmp -s "$file" "$next"; then
      rm -f "$next"
      return 0
    fi
    mv "$next" "$file"
  done
  printf 'rustfmt still changes %s after %s passes\n' "$file" "$RUSTFMT_MAX_PASSES" >&2
  return 2
}

# Print the path, at HEAD, of the rustfmt configuration that governs <path>: the nearest .rustfmt.toml or rustfmt.toml
# in its directory or an ancestor, the lookup rustfmt makes for a file. Print nothing when no ancestor has one.
head_rustfmt_config() {  # <root> <path>
  local root=$1 dir name candidate
  dir=$(dirname -- "$2")
  while :; do
    for name in .rustfmt.toml rustfmt.toml; do
      candidate=$name
      [[ $dir == . ]] || candidate=$dir/$name
      if git -C "$root" cat-file -e "HEAD:$candidate" 2>/dev/null; then
        printf '%s\n' "$candidate"
        return 0
      fi
    done
    [[ $dir == . ]] && return 0
    dir=$(dirname -- "$dir")
  done
}

# Print the line count of the base version of the Rust file <path> after format_to_fixed_point under the configuration
# that HEAD applies to it. The base version is the file at the merge base of <base> and HEAD; a file that the diff adds
# has none, and its count is 0.
formatted_base_lines() {  # <root> <base> <path>
  local root=$1 base=$2 path=$3 work status=0
  work=$(mktemp -d) || return 2
  formatted_base_in "$work" "$root" "$base" "$path" || status=$?
  rm -rf "$work"
  return "$status"
}

formatted_base_in() {  # <work> <root> <base> <path>
  local work=$1 root=$2 base=$3 path=$4 merge_base config
  merge_base=$(git -C "$root" merge-base "$base" HEAD) || return 2
  if ! git -C "$root" cat-file -e "$merge_base:$path" 2>/dev/null; then
    printf '0\n'
    return 0
  fi
  git -C "$root" show "$merge_base:$path" > "$work/base.rs" || return 2
  config=$(head_rustfmt_config "$root" "$path") || return 2
  # A file with no configuration in its ancestors gets rustfmt's defaults, as rustfmt formats it.
  if [[ -n $config ]]; then
    git -C "$root" show "HEAD:$config" > "$work/rustfmt.toml" || return 2
  else
    : > "$work/rustfmt.toml"
  fi
  format_to_fixed_point "$work/rustfmt.toml" "$work/base.rs" || return 2
  wc -l < "$work/base.rs"
}

# Print one failure per key file that the diff from <base> to HEAD of the checkout at <root> grows past the limit: its
# path, its net growth, its line count at HEAD and the limit. Return 1 after printing every failure, and 2 when a
# formatter step fails.
check_root() {  # <root> <base>
  local root=$1 base=$2 status=0 numstat added deleted path lines base_lines net_growth
  numstat=$(git -C "$root" diff --numstat --no-renames "$base...HEAD" -- rust web dev scripts)
  while IFS=$'\t' read -r added deleted path; do
    [[ -n $path ]] || continue
    case "$path" in
      */test/*|*/tests/*|*_tests.rs|*_test.rs|*/tests.rs|*.test.js|*.test.mjs|\
        *.test.sh|*_test.sh|*_tests.sh|web/static/vendor/*) continue ;;
      *.rs|*.js|*.mjs|*.sh) ;;
      *) continue ;;
    esac
    # A binary file reports `-` where the added count goes.
    if [[ $added == - ]]; then
      continue
    fi
    # A file that HEAD does not have is deleted, and a deleted file is not a key file.
    git -C "$root" cat-file -e "HEAD:$path" 2>/dev/null || continue
    lines=$(git -C "$root" show "HEAD:$path" | wc -l)
    (( lines >= KEY_FILE_LINES )) || continue
    if [[ $path == *.rs ]]; then
      # Formatter output is not new code: the growth is HEAD's line count less the formatted base's.
      base_lines=$(formatted_base_lines "$root" "$base" "$path") || return 2
      net_growth=$((lines - base_lines))
    else
      net_growth=$((added - deleted))
    fi
    (( net_growth > MAX_NET_GROWTH )) || continue
    printf '%s: %s lines of net growth in a key file of %s lines; the limit is %s\n' \
      "$path" "$net_growth" "$lines" "$MAX_NET_GROWTH" >&2
    status=1
  done <<< "$numstat"

  if (( status != 0 )); then
    printf 'Rule: `New code in its own module` in prompts/task_base.md: %s\n' \
      'new code that can stand as its own module goes into that module, and the key file keeps short calls to it.' >&2
  fi
  return "$status"
}

# Check the copy at <root> against <base> and compare its exit status, and the text it prints, with what the case
# expects. A failure must also print the rule it enforces.
expect() {  # <label> <root> <base> <wanted status: 0 or 1> <needle, empty for none>
  local label=$1 root=$2 base=$3 wanted=$4 needle=$5 got=0 out
  out=$(check_root "$root" "$base" 2>&1) || got=$?
  if [[ $got -ne $wanted ]] || { [[ -n $needle ]] && ! grep -qF -- "$needle" <<< "$out"; } ||
    { [[ $wanted -eq 1 ]] && ! grep -qF -- 'New code in its own module' <<< "$out"; }; then
    printf 'self-test FAILED: %s (exit %s, wanted %s, needle %s)\n%s\n' "$label" "$got" "$wanted" "$needle" "$out" >&2
    return 1
  fi
  printf 'self-test ok: %s\n' "$label"
  return 0
}

# Commit every change in the copy at <root> under a fixed identity.
commit_all() {  # <root> <message>
  git -C "$1" add -A
  git -C "$1" -c user.name=key-file-growth-check -c user.email=key-file-growth-check@example.invalid \
    -c commit.gpgSign=false commit -q -m "$2"
}

# Print the rustfmt configuration of the self-test repository at <max_width> columns.
rustfmt_config() {  # <max_width>
  printf 'edition = "2024"\ntab_spaces = 2\nmax_width = %s\nuse_small_heuristics = "Max"\n' "$1"
}

# Print the const items numbered <first> to <last>, one per line. rustfmt leaves each one as written at any width.
rust_items() {  # <first> <last>
  local i
  for (( i = $1; i <= $2; i++ )); do
    printf 'const ITEM_%04d: u32 = %d;\n' "$i" "$i"
  done
}

# Print the functions numbered <first> to <last>. Each call line is 104 columns wide: rustfmt keeps it on one line at
# 120 columns and wraps it at 100 columns.
wide_fns() {  # <first> <last>
  local i
  for (( i = $1; i <= $2; i++ )); do
    printf 'fn wide_%04d() -> u32 {\n' "$i"
    printf '  combine_values(alpha_argument_%04d, beta_argument_%04d, gamma_argument_%04d, ' "$i" "$i" "$i"
    printf 'delta_argument_%04d, eps)\n' "$i"
    printf '}\n'
  done
}

# Format the self-test repository's key file at 100 columns, as a head that narrows the width does.
reformat_key_to_100() {
  rustfmt_config 100 > "$self_test_dir/rust/rustfmt.toml"
  format_to_fixed_point "$self_test_dir/rust/rustfmt.toml" "$self_test_dir/rust/src/key.rs"
}

# Print the raw net growth of <path> in the self-test repository from <base> to HEAD: numstat added minus deleted.
raw_net_growth() {  # <base> <path>
  local added deleted
  read -r added deleted _ < <(git -C "$self_test_dir" diff --numstat "$1" HEAD -- "$2")
  printf '%s\n' $((added - deleted))
}

# Prove the guard on synthetic repositories. Each case starts from the base commit, so one case's edits never reach the
# next case. The copy lives in a global so the EXIT trap can still name it after the function returns.
self_test() {
  local status=0 base legacy_base
  self_test_dir=$(mktemp -d)
  trap 'rm -rf "$self_test_dir"' EXIT
  git init -q "$self_test_dir"
  mkdir -p "$self_test_dir/rust/src/tests" "$self_test_dir/web/static/js" "$self_test_dir/web/static/vendor" \
    "$self_test_dir/scripts" "$self_test_dir/dev"
  rustfmt_config 120 > "$self_test_dir/rust/rustfmt.toml"
  # The Rust key file is 960 const items and 40 functions: 1080 lines, already formatted at 120 columns.
  { rust_items 1 960; wide_fns 1 40; } > "$self_test_dir/rust/src/key.rs"
  seq 1 1000 > "$self_test_dir/rust/src/tests/big.rs"
  seq 1 1000 > "$self_test_dir/web/static/js/key.js"
  seq 1 1000 > "$self_test_dir/scripts/key.sh"
  seq 1 1000 > "$self_test_dir/dev/key.mjs"
  seq 1 1000 > "$self_test_dir/rust/src/data.json"
  seq 1 1000 > "$self_test_dir/dev/check.test.mjs"
  seq 1 1000 > "$self_test_dir/scripts/check.test.sh"
  seq 1 10 > "$self_test_dir/rust/src/small.rs"
  commit_all "$self_test_dir" base
  base=$(git -C "$self_test_dir" rev-parse HEAD)

  # Rewriting 50 existing lines in place does not grow the key file.
  {
    rust_items 2001 2050
    tail -n +51 "$self_test_dir/rust/src/key.rs"
  } > "$self_test_dir/rust/src/key.rewritten"
  mv "$self_test_dir/rust/src/key.rewritten" "$self_test_dir/rust/src/key.rs"
  commit_all "$self_test_dir" rewrite
  expect 'an in-place rewrite of 50 lines passes' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A short call into the key file, with the new code in its own module, keeps the rule.
  printf '%s\n' 'const CALL_ONE: () = module::one();' 'const CALL_TWO: () = module::two();' \
    'const CALL_THREE: () = module::three();' >> "$self_test_dir/rust/src/key.rs"
  seq 1 200 > "$self_test_dir/rust/src/module.rs"
  commit_all "$self_test_dir" keep
  expect 'a short call and a new module pass' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # Net growth over the limit in a key file breaks the rule at the file's path.
  rust_items 1001 1050 >> "$self_test_dir/rust/src/key.rs"
  commit_all "$self_test_dir" grow
  expect 'a key file that gains 50 lines fails at its path' "$self_test_dir" "$base" 1 \
    'rust/src/key.rs: 50 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A Rust key file that the diff adds has no base version, so all of its lines count.
  rust_items 1 1050 > "$self_test_dir/rust/src/new_key.rs"
  commit_all "$self_test_dir" new-rust-key
  expect 'a new Rust key file of 1050 lines fails at its path' "$self_test_dir" "$base" 1 \
    'rust/src/new_key.rs: 1050 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A pure reformat under a changed width passes. The raw diff adds more than the limit, so only the formatter discount
  # lets it pass.
  reformat_key_to_100
  commit_all "$self_test_dir" reformat
  (( $(raw_net_growth "$base" rust/src/key.rs) > MAX_NET_GROWTH )) ||
    { printf 'self-test FAILED: the reformat adds no more than %s raw lines, so it proves nothing\n' \
      "$MAX_NET_GROWTH" >&2; status=1; }
  expect 'a pure reformat under a changed width passes' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A reformat plus 21 lines of new code in one key file fails: the formatter discount leaves the new code to count.
  reformat_key_to_100
  rust_items 1001 1021 >> "$self_test_dir/rust/src/key.rs"
  commit_all "$self_test_dir" reformat-grow-21
  expect 'a reformat plus 21 lines of new code fails at its path' "$self_test_dir" "$base" 1 \
    'rust/src/key.rs: 21 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A reformat plus 20 lines of new code passes: the limit is inclusive.
  reformat_key_to_100
  rust_items 1001 1020 >> "$self_test_dir/rust/src/key.rs"
  commit_all "$self_test_dir" reformat-grow-20
  expect 'a reformat plus 20 lines of new code passes' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # The same growth in a key file under web/ breaks the rule too.
  seq 1001 1050 >> "$self_test_dir/web/static/js/key.js"
  commit_all "$self_test_dir" grow-web
  expect 'a web key file that gains 50 lines fails at its path' "$self_test_dir" "$base" 1 \
    'web/static/js/key.js: 50 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A large new upstream release file under web/static/vendor/ is kept as published, so it passes.
  seq 1 1200 > "$self_test_dir/web/static/vendor/upstream.min.js"
  commit_all "$self_test_dir" vendor
  expect 'a large new vendor file passes' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # The same 1200 lines of net growth in a key file under web/static/js still fails.
  seq 1001 2200 >> "$self_test_dir/web/static/js/key.js"
  commit_all "$self_test_dir" grow-web-1200
  expect 'a web/static/js key file that gains 1200 lines fails at its path' "$self_test_dir" "$base" 1 \
    'web/static/js/key.js: 1200 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # Maintenance source under dev/ uses the same limit.
  seq 1001 1050 >> "$self_test_dir/dev/key.mjs"
  commit_all "$self_test_dir" grow-dev
  expect 'a dev key file that gains 50 lines fails at its path' "$self_test_dir" "$base" 1 \
    'dev/key.mjs: 50 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # The same growth in an operator shell script is covered by the same rule.
  seq 1001 1050 >> "$self_test_dir/scripts/key.sh"
  commit_all "$self_test_dir" grow-shell
  expect 'a shell key file that gains 50 lines fails at its path' "$self_test_dir" "$base" 1 \
    'scripts/key.sh: 50 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A file under the key-file size passes, and so do a test file and a data file of any size.
  seq 11 60 >> "$self_test_dir/rust/src/small.rs"
  seq 1001 1050 >> "$self_test_dir/rust/src/tests/big.rs"
  seq 1001 1050 >> "$self_test_dir/rust/src/data.json"
  seq 1001 1050 >> "$self_test_dir/dev/check.test.mjs"
  seq 1001 1050 >> "$self_test_dir/scripts/check.test.sh"
  commit_all "$self_test_dir" small-test-and-data
  expect 'a small file, test files and a data file pass' "$self_test_dir" "$base" 0 '' || status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  # A legacy crate keeps its own 120-column rustfmt.toml under the 100-column root. Its key file is formatted at 120
  # columns, so the base version is formatted under that file's configuration: 50 new lines in it fail.
  rustfmt_config 100 > "$self_test_dir/rust/rustfmt.toml"
  mkdir -p "$self_test_dir/rust/legacy/src"
  rustfmt_config 120 > "$self_test_dir/rust/legacy/rustfmt.toml"
  { rust_items 1 200; wide_fns 1 300; } > "$self_test_dir/rust/legacy/src/key.rs"
  format_to_fixed_point "$self_test_dir/rust/legacy/rustfmt.toml" "$self_test_dir/rust/legacy/src/key.rs" || status=1
  commit_all "$self_test_dir" legacy-base
  legacy_base=$(git -C "$self_test_dir" rev-parse HEAD)
  rust_items 201 250 >> "$self_test_dir/rust/legacy/src/key.rs"
  commit_all "$self_test_dir" legacy-grow
  expect 'a legacy-crate key file that gains 50 lines fails at its path' "$self_test_dir" "$legacy_base" 1 \
    'rust/legacy/src/key.rs: 50 lines of net growth' || status=1
  git -C "$self_test_dir" reset -q --hard "$legacy_base"

  # The migration deletes that override and formats the crate at 100 columns: the formatter output is not growth.
  git -C "$self_test_dir" rm -q "$self_test_dir/rust/legacy/rustfmt.toml"
  format_to_fixed_point "$self_test_dir/rust/rustfmt.toml" "$self_test_dir/rust/legacy/src/key.rs" || status=1
  commit_all "$self_test_dir" legacy-migrate
  expect 'a legacy crate whose override is deleted and formatted at 100 passes' "$self_test_dir" "$legacy_base" 0 '' ||
    status=1
  git -C "$self_test_dir" reset -q --hard "$base"

  return "$status"
}

case "${1:-}" in
  '')
    printf 'usage: dev/check-key-file-growth.sh <base-ref> | --self-test\n' >&2
    exit 2
    ;;
  --self-test) self_test ;;
  *)
    cd "$(git rev-parse --show-toplevel)"
    check_root "$PWD" "$1"
    ;;
esac
