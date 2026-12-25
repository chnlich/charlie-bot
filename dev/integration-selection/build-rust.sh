#!/usr/bin/env bash
# Usage: build-rust.sh OUTPUT_DIR
# Compiles the workspace once for the rust-integration shards. It writes OUTPUT_DIR/tests.tar.zst, a nextest archive of the
# test binaries with the programs of their packages, and OUTPUT_DIR/extra.tar.zst with what the tests also run and the
# archive leaves out: the cargo examples, and the programs of the packages that have no integration test (tests look
# those up beside their test binary through the shell harness's `built_binary`).
set -euo pipefail

output=$1
mkdir -p "$output"
output=$(cd "$output" && pwd)
cd "$(dirname "$0")/../../rust"

# Each large reply test serializes a 773 MB log before it starts the submissions. Use the same profile for both builds.
profile=profile.dev.package.charliebot-web-reply.opt-level=1

cargo nextest archive --config "$profile" --locked --workspace --profile integration \
  --archive-file "$output/tests.tar.zst"

# The programs of the packages with no integration test, one "package program" per line.
untested=$(cargo metadata --locked --no-deps --format-version 1 | jq -r '.packages[]
  | select(any(.targets[]; .kind == ["test"]) | not)
  | .name as $package | .targets[] | select(.kind == ["bin"]) | "\($package) \(.name)"')
: >"$output/extra.txt"
if [ -n "$untested" ]; then
  while read -r _ program; do
    echo "debug/$program" >>"$output/extra.txt"
  done <<<"$untested"
  # Every target of the workspace, so that the features are those of the archive build and only these programs are
  # left to compile.
  cargo build --config "$profile" --locked --workspace --all-targets
fi
# The archive build compiles the examples, as `cargo test` does. Cargo also leaves a hashed copy of each, which no test
# names.
find target/debug/examples -maxdepth 1 -type f -executable ! -name '*-????????????????' -printf 'debug/examples/%f\n' \
  >>"$output/extra.txt"
tar -C target --zstd -cf "$output/extra.tar.zst" -T "$output/extra.txt"
