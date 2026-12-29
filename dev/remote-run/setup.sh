#!/usr/bin/env bash
# Install the build host's toolchain state: uv, Rust, cargo-nextest, sccache, Node, the build slots, and
# remote-exec.pl with its modules.
#
#   setup.sh [host...]
#
# Run from the directory to work in. With no host, it sets up every host of remote_run.hosts in order; with hosts, only
# those, each of which must be listed. Setup never skips a host: a host that does not answer stops the run and is named,
# so the other hosts of the list wait for a rerun. A project with pyproject.toml needs its .venv present,
# because setup installs the CPython patch release it pins; a directory without one gets no
# Python. The state lands under the remote base, $HOME-relative on each build host; see README.md.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd -P)
source "$SCRIPT_DIR/common.sh"
source "$SCRIPT_DIR/build-hosts.sh"

uv_release=0.13.1
sccache_release=0.18.0
# The node runner of the unit-test time gate (dev/check-unit-test-time.mjs) reruns each test from the JUnit
# testcase's file attribute, which this release's reporter writes and Node 20's omits.
node_release=24.22.2
# cargo-nextest's release and checksums live in this installer, which CI runs too.
nextest_installer=$(<"$SCRIPT_DIR/../install-cargo-nextest.sh")

# The release artifacts of one build host architecture: the uv and sccache target triples, the Node arch name, and each
# artifact's sha256 as its release publishes it. An architecture without a row stops the setup.
select_artifacts() {
  case "$1" in
    aarch64)
      uv_triple=aarch64-unknown-linux-gnu
      uv_checksum=9041c73c99fdc5892cf128140beb354eca9231d502068cc36e6cb53a8e59ad14
      sccache_triple=aarch64-unknown-linux-musl
      sccache_checksum=2b3284d5da3b46a47dc4229e75bb7b88ac4aa99c8d754fb7d2f84997e5a4354a
      node_arch=linux-arm64
      node_checksum=95c264150aceb7f3437a29fd6984924f5f8d1511ea3cbd6c508b83f6c555dae2
      ;;
    x86_64)
      uv_triple=x86_64-unknown-linux-gnu
      uv_checksum=eadd9d27c134ab5ac1ffd4473b97a741407f3ea238288f03121fc4deddf90220
      sccache_triple=x86_64-unknown-linux-musl
      sccache_checksum=45f1447fbe231e3037bde351ef70677dd212216c8d62ae7ca409fecc4d6acc89
      node_arch=linux-x64
      node_checksum=361718c444e49af2ca5a110c83ba6a8901143f23ab285ebbef0341f391f482a9
      ;;
    *)
      printf 'setup: no release artifacts for build host architecture %s\n' "$1" >&2
      exit 2
      ;;
  esac
}

remote_run_read_config
remote_run_validate_base
remote_run_local_preflight
remote_run_resolve_root
python_version=''
if remote_run_has_python_project "$REMOTE_RUN_WORKTREE_ROOT"; then
  remote_run_read_local_python_version "$REMOTE_RUN_WORKTREE_ROOT"
  python_version=$REMOTE_RUN_LOCAL_PYTHON_VERSION
fi

targets=()
if (( $# == 0 )); then
  targets=("${REMOTE_RUN_HOSTS[@]}")
else
  for host in "$@"; do
    if ! remote_run_is_listed_host "$host"; then
      printf 'setup: %s is not in remote_run.hosts\n' "$host" >&2
      exit 2
    fi
    targets+=("$host")
  done
fi

remote_setup_template=$(cat <<'REMOTE'
set -euo pipefail
umask 077
base="$HOME/__REMOTE_BASE__"
install -d -m 700 "$base" "$base/bin" "$base/python" "$base/cache/uv" \
  "$base/cargo/bin" "$base/rustup" "$base/trees" "$base/tree-owners" \
  "$base/cache/sccache" "$base/node" "$base/slots"
for tool in curl sha256sum tar perl; do
  command -v "$tool" >/dev/null || { printf 'setup: %s is missing on the build host\n' "$tool" >&2; exit 2; }
done
for index in 1 2 3 4; do
  lock="$base/slots/slot-$index.lock"
  if [[ ! -e "$lock" ]]; then
    install -m 600 /dev/null "$lock"
  fi
done

export CARGO_HOME="$base/cargo"
export RUSTUP_HOME="$base/rustup"
export UV_CACHE_DIR="$base/cache/uv"
export SCCACHE_DIR="$base/cache/sccache"
export SCCACHE_CACHE_SIZE=50G
export PATH="$base/node/bin:$base/bin:$CARGO_HOME/bin:$HOME/.local/bin:$PATH"
uv="$base/bin/uv"
uv_archive="$base/uv-__UV_TRIPLE__-__UV_RELEASE__.tar.gz"
uv_url="https://releases.astral.sh/github/uv/releases/download/__UV_RELEASE__/uv-__UV_TRIPLE__.tar.gz"
if [[ ! -f "$uv_archive" ]]; then
  curl --proto '=https' --tlsv1.2 -fsSL "$uv_url" -o "$uv_archive"
fi
printf '%s  %s\n' '__UV_CHECKSUM__' "$uv_archive" | sha256sum --check --status
uv_version_line=''
if [[ -x "$uv" ]]; then
  uv_version_line=$("$uv" --version)
fi
if [[ "$uv_version_line" != 'uv __UV_RELEASE__ (__UV_TRIPLE__)' ]]; then
  tar -xzf "$uv_archive" --strip-components=1 -C "$base/bin"
  uv_version_line=$("$uv" --version)
  if [[ "$uv_version_line" != 'uv __UV_RELEASE__ (__UV_TRIPLE__)' ]]; then
    printf 'setup: expected uv __UV_RELEASE__ on the build host, got %s\n' "$uv_version_line" >&2
    exit 2
  fi
fi
if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain none
fi

export UV_PYTHON_INSTALL_DIR="$base/python"
local_python_version='__LOCAL_PYTHON_VERSION__'
if [[ -n "$local_python_version" ]]; then
  "$uv" python install --no-bin "$local_python_version"
  python_path=$("$uv" python find "$local_python_version")
  host_python_version=$("$python_path" --version)
  if [[ "$host_python_version" != "Python $local_python_version" ]]; then
    printf 'setup: Python version mismatch: the local project is Python %s; the build host uv is %s\n' \
      "$local_python_version" "$host_python_version" >&2
    exit 2
  fi
fi

rustup="$CARGO_HOME/bin/rustup"
sccache="$base/bin/sccache"
sccache_archive="$base/sccache-v__SCCACHE_RELEASE__-__SCCACHE_TRIPLE__.tar.gz"
sccache_url="https://github.com/mozilla/sccache/releases/download/v__SCCACHE_RELEASE__/sccache-v__SCCACHE_RELEASE__-__SCCACHE_TRIPLE__.tar.gz"
sccache_version_line=''
if [[ -x "$sccache" ]]; then
  sccache_version_line=$("$sccache" --version)
fi
if [[ "$sccache_version_line" != 'sccache __SCCACHE_RELEASE__' ]]; then
  if [[ ! -f "$sccache_archive" ]]; then
    curl --proto '=https' --tlsv1.2 -fsSL "$sccache_url" -o "$sccache_archive"
  fi
  printf '%s  %s\n' '__SCCACHE_CHECKSUM__' "$sccache_archive" | sha256sum --check --status
  tar -xzf "$sccache_archive" --strip-components=1 -C "$base/bin"
  sccache_version_line=$("$sccache" --version)
  if [[ "$sccache_version_line" != 'sccache __SCCACHE_RELEASE__' ]]; then
    printf 'setup: expected sccache __SCCACHE_RELEASE__ on the build host, got %s\n' "$sccache_version_line" >&2
    exit 2
  fi
fi
node="$base/node/bin/node"
node_archive="$base/node-v__NODE_RELEASE__-__NODE_ARCH__.tar.gz"
node_url="https://nodejs.org/dist/v__NODE_RELEASE__/node-v__NODE_RELEASE__-__NODE_ARCH__.tar.gz"
node_version_line=''
if [[ -x "$node" ]] && "$base/node/bin/npm" --version >/dev/null 2>&1; then
  node_version_line=$("$node" --version)
fi
if [[ "$node_version_line" != 'v__NODE_RELEASE__' ]]; then
  if [[ ! -f "$node_archive" ]]; then
    curl --proto '=https' --tlsv1.2 -fsSL "$node_url" -o "$node_archive"
  fi
  printf '%s  %s\n' '__NODE_CHECKSUM__' "$node_archive" | sha256sum --check --status
  # A release unpacked over another mixes the two npm module trees, and npm then fails to load. The release
  # unpacks into a fresh directory that replaces the old one.
  rm -rf -- "$base/node.new" "$base/node.old"
  install -d -m 700 "$base/node.new"
  tar -xzf "$node_archive" --strip-components=1 -C "$base/node.new"
  mv -- "$base/node" "$base/node.old"
  mv -- "$base/node.new" "$base/node"
  rm -rf -- "$base/node.old"
  node_version_line=$("$node" --version)
  if [[ "$node_version_line" != 'v__NODE_RELEASE__' ]]; then
    printf 'setup: expected Node v__NODE_RELEASE__ on the build host, got %s\n' "$node_version_line" >&2
    exit 2
  fi
fi

"$rustup" toolchain install 1.99.0 --profile minimal --component clippy --component rustfmt
"$rustup" default 1.99.0
bash <<'NEXTEST_INSTALLER'
__NEXTEST_INSTALLER__
NEXTEST_INSTALLER
"$CARGO_HOME/bin/rustc" --version
"$CARGO_HOME/bin/cargo" --version
"$uv" --version
"$sccache" --version
"$sccache" --show-stats >/dev/null
"$node" --version
"$base/node/bin/npm" --version
REMOTE
)
python_note=''
if [[ -n "$python_version" ]]; then
  python_note=", CPython $python_version"
fi

# Each target is set up in turn. Its architecture picks the artifacts, and a failure stops the run with the target named.
for host in "${targets[@]}"; do
  REMOTE_RUN_HOST=$host
  remote_run_require_host
  arch_status=0
  remote_run_capture 'uname -m' || arch_status=$?
  if (( arch_status != 0 )); then
    printf 'setup: cannot read the architecture of build host %s (status %s): %s\n' \
      "$host" "$arch_status" "$REMOTE_RUN_OUTPUT" >&2
    exit "$arch_status"
  fi
  arch=$REMOTE_RUN_OUTPUT
  select_artifacts "$arch"

  remote_setup=${remote_setup_template//__REMOTE_BASE__/$REMOTE_RUN_REMOTE_BASE}
  remote_setup=${remote_setup//__UV_TRIPLE__/$uv_triple}
  remote_setup=${remote_setup//__UV_RELEASE__/$uv_release}
  remote_setup=${remote_setup//__UV_CHECKSUM__/$uv_checksum}
  remote_setup=${remote_setup//__SCCACHE_TRIPLE__/$sccache_triple}
  remote_setup=${remote_setup//__SCCACHE_RELEASE__/$sccache_release}
  remote_setup=${remote_setup//__SCCACHE_CHECKSUM__/$sccache_checksum}
  remote_setup=${remote_setup//__NODE_ARCH__/$node_arch}
  remote_setup=${remote_setup//__NODE_RELEASE__/$node_release}
  remote_setup=${remote_setup//__NODE_CHECKSUM__/$node_checksum}
  remote_setup=${remote_setup//__LOCAL_PYTHON_VERSION__/$python_version}
  # Quoted, so bash 5.2 keeps each & of the installer instead of putting the matched text there.
  remote_setup=${remote_setup//__NEXTEST_INSTALLER__/"$nextest_installer"}

  if remote_run_stream "$remote_setup"; then
    :
  else
    status=$?
    printf 'setup.sh: the toolchain setup on build host %s failed (status %s)\n' "$host" "$status" >&2
    exit "$status"
  fi

  remote_run_refresh_remote_exec || remote_run_exit_step "$?"
  printf 'setup complete on build host %s (%s): Node %s with npm, Rust 1.99.0%s, sccache, clippy, rustfmt, cargo-nextest, and four Cargo slots are ready\n' \
    "$host" "$arch" "$node_release" "$python_note" >&2
done
