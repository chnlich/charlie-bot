# Vendored crates

- `starlark/`: the crates.io package `starlark` 0.14.3 (Apache-2.0, github.com/facebook/starlark-rust), with these
  changes: `Cargo.toml` no longer turns on `serde_json/arbitrary_precision`, drops its dev-dependency and names no
  author address, and the
  test-only directories `src/tests` and `src/docs/tests` are left out.
