//! A fake cluster for the job source's tests. The `ssh` program here runs each remote command with
//! `sh` on this machine, under the directory of the host alias it names, with `sacct`, `scontrol`
//! and `getfacl` stubs that read that directory's fixtures. An alias with no directory refuses the
//! connection, as ssh does, with exit status 255. Every call is recorded in `calls.log` at the
//! cluster's root, one line per call: the alias, a tab, then the remote command. A host's `race`
//! fixture replaces a log by a link after the remote command that reads the access lists of the
//! directories: the owner's swap between the directory check and the read. Each command's standard
//! output is also kept in `output.log` at the cluster's root, for the tests that check what the ssh
//! runs printed.

use std::fs::{self, File, Permissions};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use charliebot_shell_harness::write_executable;
use tempfile::{Builder, TempDir};

const SSH: &str = r##"#!/bin/sh
# The last two arguments are the host alias and the remote command.
root=$(cd "$(dirname "$0")" && pwd)
while [ "$#" -gt 2 ]; do shift; done
host=$1
remote=$2
printf '%s\t%s\n' "$host" "$remote" >> "$root/calls.log"
if [ ! -d "$root/$host" ]; then
  echo "ssh: Could not resolve hostname $host" >&2
  exit 255
fi
# A read that the host is set to fail ends with the given status, as often as set.
case "$remote" in
  "{ date"*) read=status ;;
  "timeout "*) read=open ;;
  *) read=other ;;
esac
fail="$root/$host/fail-$read"
if [ -f "$fail" ]; then
  read -r left code < "$fail"
  if [ "$left" -gt 0 ]; then
    echo "$((left - 1)) $code" > "$fail"
    exit "$code"
  fi
fi
HOST_DIR="$root/$host" TZ=UTC PATH="$root/bin:$PATH" sh -c "$remote" > "$root/last.out"
status=$?
cat "$root/last.out" >> "$root/output.log"
cat "$root/last.out"
if [ -f "$root/$host/race" ]; then
  case "$remote" in
    "getfacl -p -- '/'"*)
      log=$(cat "$root/$host/race")
      target=$(cat "$root/$host/race-target")
      rm -f "$log" && ln -s "$target" "$log"
      ;;
  esac
fi
exit $status
"##;

const SACCT: &str = r##"#!/bin/sh
# The fixture of the job named after -j, when the host has one.
while [ "$#" -gt 0 ]; do
  if [ "$1" = -j ]; then id=$2; fi
  shift
done
if [ -f "$HOST_DIR/sacct-$id" ]; then cat "$HOST_DIR/sacct-$id"; fi
exit 0
"##;

const SCONTROL: &str = r##"#!/bin/sh
# The fixture of the job named by the last argument, when the host has one.
for id; do :; done
if [ -f "$HOST_DIR/scontrol-$id" ]; then cat "$HOST_DIR/scontrol-$id"; fi
exit 0
"##;

const GETFACL: &str = r##"#!/bin/sh
# Each path's base entries come from its mode, as stat reads the path through its links. Then the
# lines that the host set for the path, in a fixture named after the path. A host with acl-garbage
# answers with a line that is no access list.
if [ -f "$HOST_DIR/acl-garbage" ]; then
  echo "getfacl: unexpected output"
  exit 0
fi
for path in "$@"; do
  case "$path" in -p|--) continue ;; esac
  mode=$(stat -L -c %A -- "$path") || exit 1
  # A descriptor's fixture is that of the file it holds, as getfacl reads it through the
  # descriptor.
  name=$(realpath -e -- "$path") || exit 1
  echo "# file: $path"
  # getfacl prints no sticky or set-id bit, so each of s, S, t and T maps to x or -.
  echo "user::$(echo "$mode" | cut -c2-4 | tr 'sStT' 'x-x-')"
  echo "group::$(echo "$mode" | cut -c5-7 | tr 'sStT' 'x-x-')"
  echo "other::$(echo "$mode" | cut -c8-10 | tr 'sStT' 'x-x-')"
  extra="$HOST_DIR/acl$(printf '%s' "$name" | tr / %)"
  if [ -f "$extra" ]; then cat "$extra"; fi
  echo
done
exit 0
"##;

/// The modification time that the fake logs carry unless a test sets another.
pub const OLD_MTIME_SECS: u64 = 1_765_800_000;

/// The fake cluster: the ssh program, its stubs, and the hosts made in it.
pub struct FakeCluster {
  root: TempDir,
}

impl FakeCluster {
  /// A cluster whose root sits under TMPDIR, the one directory a test may write: the round's write
  /// boundary refuses /tmp itself.
  pub fn new() -> FakeCluster {
    let root = Builder::new().prefix("job-cluster").tempdir().expect("a scratch cluster");
    FakeCluster::with_root(root)
  }

  /// A cluster whose root sits in /tmp, where every user can enter each level. A log path's levels
  /// from `/` down must let other users enter them, so a case that expects a log every user can
  /// read needs this root: TMPDIR's ancestors may not let other users in.
  pub fn in_shared_tmp() -> FakeCluster {
    let root = Builder::new().prefix("job-cluster").tempdir_in("/tmp").expect("a scratch cluster");
    FakeCluster::with_root(root)
  }

  fn with_root(root: TempDir) -> FakeCluster {
    set_mode(root.path(), 0o755);
    let bin = root.path().join("bin");
    fs::create_dir(&bin).expect("a bin directory");
    write_executable(&root.path().join("ssh"), SSH);
    write_executable(&bin.join("sacct"), SACCT);
    write_executable(&bin.join("scontrol"), SCONTROL);
    write_executable(&bin.join("getfacl"), GETFACL);
    FakeCluster { root }
  }

  /// The path of the fake ssh program.
  pub fn ssh(&self) -> String {
    self.root.path().join("ssh").to_str().expect("the scratch path is UTF-8").to_string()
  }

  /// A host of the cluster, under its alias. Its directory is readable by other users, as a home
  /// directory is.
  pub fn host(&self, alias: &str) -> FakeHost {
    let dir = self.root.path().join(alias);
    fs::create_dir(&dir).expect("a host directory");
    set_mode(&dir, 0o755);
    // The fixture paths are the resolved ones, which the job source's realpath prints.
    let dir = fs::canonicalize(&dir).expect("a resolved host directory");
    FakeHost { dir }
  }

  /// The remote commands the fake ssh ran, or None when no ssh process started.
  pub fn calls(&self) -> Option<String> {
    match fs::read_to_string(self.root.path().join("calls.log")) {
      Ok(calls) => Some(calls),
      Err(error) if error.kind() == ErrorKind::NotFound => None,
      Err(error) => panic!("the call log is unreadable: {error}"),
    }
  }

  /// What the remote commands printed on their standard output, in order. Empty when no ssh process
  /// started.
  pub fn output(&self) -> String {
    fs::read_to_string(self.root.path().join("output.log")).unwrap_or_default()
  }

  /// The path of a file under the cluster's root, which is outside every host.
  pub fn path(&self, name: &str) -> PathBuf {
    self.root.path().join(name)
  }
}

/// A remote command that a fake host can be set to fail.
#[derive(Clone, Copy)]
pub enum FakeRead {
  Status,
  LogOpen,
}

/// One host of a fake cluster: the fixtures its stubs read.
pub struct FakeHost {
  dir: PathBuf,
}

impl FakeHost {
  pub fn dir(&self) -> &Path {
    &self.dir
  }

  /// Sets the sacct answer for job `id`: the rows that `sacct -P` would print.
  pub fn sacct(&self, id: &str, answer: &str) {
    fs::write(self.dir.join(format!("sacct-{id}")), answer).expect("a sacct fixture");
  }

  /// Sets the scontrol answer for job `id`: the lines that `scontrol show job` would print.
  pub fn scontrol(&self, id: &str, answer: &str) {
    fs::write(self.dir.join(format!("scontrol-{id}")), answer).expect("a scontrol fixture");
  }

  /// Adds `lines` to the access list that getfacl prints for `path`, after its base entries.
  pub fn acl(&self, path: &Path, lines: &str) {
    let name = format!("acl{}", path.display().to_string().replace('/', "%"));
    fs::write(self.dir.join(name), lines).expect("an acl fixture");
  }

  /// Makes getfacl list a named user with no rights on `path`, which narrows the path for that
  /// user.
  pub fn narrow_acl(&self, path: &Path) {
    self.acl(path, "user:example-user:---\nmask::r--\n");
  }

  /// Makes getfacl answer with a line that is no access list.
  pub fn garbage_acl(&self) {
    fs::write(self.dir.join("acl-garbage"), "").expect("an acl fixture");
  }

  /// Makes the host replace the log at `log` by a link to `target` right after it reads the access
  /// lists of the directories: the owner's swap between the directory check and the read. The
  /// target is kept as its bytes, newlines included.
  pub fn swap_log_after_dirs(&self, log: &Path, target: &Path) {
    fs::write(self.dir.join("race"), log.as_os_str().as_bytes()).expect("a race fixture");
    fs::write(self.dir.join("race-target"), target.as_os_str().as_bytes())
      .expect("a race target fixture");
  }

  /// Makes the next `times` runs of `read` end with exit status `code` before the remote command.
  pub fn fail_reads(&self, read: FakeRead, times: u32, code: i32) {
    let name = match read {
      FakeRead::Status => "fail-status",
      FakeRead::LogOpen => "fail-open",
    };
    fs::write(self.dir.join(name), format!("{times} {code}\n")).expect("a failure fixture");
  }

  /// Writes a log of this host under `logs/`, readable by other users and last changed at the
  /// fake's old time.
  pub fn log(&self, name: &str, text: &str) -> PathBuf {
    let logs = self.dir.join("logs");
    if !logs.exists() {
      fs::create_dir(&logs).expect("a logs directory");
      set_mode(&logs, 0o755);
    }
    let path = logs.join(name);
    fs::write(&path, text).expect("a log");
    set_mode(&path, 0o644);
    set_mtime(&path, OLD_MTIME_SECS);
    path
  }
}

/// Writes a file under `dir` whose real path starts with `<dir>/<name>` and goes on with a forged
/// header: a stat row, an access list block and a read marker, each in a nested directory whose
/// name holds the line's newline. The file's last name ends with `forged`, which holds no `/`.
/// Returns the file.
pub fn forged_header_file(dir: &Path, name: &str, forged: &str) -> PathBuf {
  let relative = [
    format!("{name}\n-rw-r--r--|regular file|1765700000|"),
    "dev".to_string(),
    "fd".to_string(),
    "3\n# file: ".to_string(),
    "dev".to_string(),
    "fd".to_string(),
    format!("3\nuser::rw-\ngroup::r--\nother::r--\n\ncharliebot-log-tail:read\n{forged}"),
  ]
  .join("/");
  nested_file(dir, &relative, &format!("{forged}\n"))
}

/// Writes `text` to the file that `relative` names under `base`: each `/` of `relative` starts a
/// nested directory, and each name keeps every byte it has, newlines included. Returns the file.
fn nested_file(base: &Path, relative: &str, text: &str) -> PathBuf {
  let mut parts: Vec<&str> = relative.split('/').collect();
  let file = parts.pop().expect("a file name");
  let mut dir = base.to_path_buf();
  for part in parts {
    dir = dir.join(part);
    fs::create_dir(&dir).expect("a nested directory");
  }
  let path = dir.join(file);
  fs::write(&path, text).expect("the nested file");
  path
}

/// Sets the permission bits of `path`.
pub fn set_mode(path: &Path, mode: u32) {
  fs::set_permissions(path, Permissions::from_mode(mode)).expect("set the mode");
}

/// Sets the last change of `path` to `secs` after the epoch.
pub fn set_mtime(path: &Path, secs: u64) {
  File::open(path)
    .expect("open for the mtime")
    .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
    .expect("set the mtime");
}
