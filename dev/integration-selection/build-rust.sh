#!/usr/bin/env bash
# Usage: build-rust.sh OUTPUT_DIR
# Compiles once what the rust-integration shards run. It writes OUTPUT_DIR/tests.tar.zst, a nextest archive of the test
# binaries that hold an ignored test, and OUTPUT_DIR/extra.tar.zst with what the tests also run and the archive leaves
# out: the cargo examples, and the programs of the workspace that nextest did not take (tests look those up beside their
# test binary through the shell harness's `built_binary`).
# The shards run only ignored tests and every one of them waits for this build, so cargo gets only the targets that
# build-targets.mjs chooses. rust-test fails when that choice misses an ignored test.
set -euo pipefail

output=$1
mkdir -p "$output"
output=$(cd "$output" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../../rust"

# Each large reply test reads a 773 MB log. Use the same profile for every build here.
profile=profile.dev.package.charliebot-web-reply.opt-level=1

choice=$(node "$here/build-targets.mjs" args)
{
  read -ra packages
  read -ra targets
} <<<"$choice"

# The list builds every chosen test binary and asks each for its tests, so a binary's first ignored test takes it into the
# archive.
binaries=$(cargo nextest list --config "$profile" --locked "${packages[@]}" "${targets[@]}" --profile integration \
  --run-ignored only --message-format json | jq -r '[."rust-suites"[]
    | select(any(.testcases[]; ."filter-match".status == "matches"))
    | "binary_id(=\(."binary-id"))"] | join(" + ")')

cargo nextest archive --config "$profile" --locked "${packages[@]}" "${targets[@]}" --profile integration \
  --filterset "$binaries" --archive-file "$output/tests.tar.zst"

# The programs of the workspace that the archive lacks: nextest takes a package's programs only with its test binaries,
# and only for a package that has an integration test. The package selection is that of the archive build, so the
# features are too.
cargo build --config "$profile" --locked "${packages[@]}" --bins --examples
tar --zstd -tf "$output/tests.tar.zst" >"$output/archived.txt"
cargo metadata --locked --no-deps --format-version 1 |
  jq -r '.packages[].targets[] | select(.kind == ["bin"]) | "debug/\(.name)"' >"$output/programs.txt"
awk 'NR == FNR { archived[$0]; next } !(("target/" $0) in archived)' \
  "$output/archived.txt" "$output/programs.txt" >"$output/extra.txt"
rm "$output/archived.txt" "$output/programs.txt"
# Cargo leaves a hashed copy of each example beside it, which no test names.
find target/debug/examples -maxdepth 1 -type f -executable ! -name '*-????????????????' -printf 'debug/examples/%f\n' \
  >>"$output/extra.txt"
tar -C target --zstd -cf "$output/extra.tar.zst" -T "$output/extra.txt"
