//! The batch-mode ssh invocations. The remote probes share one ControlMaster per host, and the held sessions and the
//! CLI's remote launcher each open their own connection, so no process depends on a master that another one owns.

use std::fs::DirBuilder;
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use crate::paths;

/// The ssh executable's name, which the argv builders run and the agent guard and the probes match or name.
pub const SSH_PROGRAM: &str = "ssh";

/// The URL scheme of an ssh remote, as in `ssh://host/path`.
pub const SSH_SCHEME: &str = "ssh";

/// The ssh `ConnectTimeout`, in seconds.
pub const CONNECT_TIMEOUT_SECONDS: u32 = 10;

/// The ssh option that turns off ssh's own prompts (password, passphrase, host key). A login that the server holds for
/// an approval still waits, so the caller bounds the run.
pub const BATCH_MODE_OPTION: &str = "BatchMode=yes";

/// The ssh option that bounds the connection attempt at `CONNECT_TIMEOUT_SECONDS`.
pub fn connect_timeout_option() -> String {
  format!("ConnectTimeout={CONNECT_TIMEOUT_SECONDS}")
}

/// How long a ControlMaster stays up after its last use, in seconds.
pub const CONTROL_PERSIST_SECONDS: u32 = 1200;

/// The remote directory that holds the files of each launch and of each trigger watch, under the remote home.
///
/// `$HOME` is expanded by the remote shell, so the word stays unexpanded here. The launch reads the expanded home back,
/// so the launch record and the watch targets hold absolute paths. The directory sits under the home, not `/tmp`: a
/// login pod's `/tmp` is local disk that a pod restart drops, and its home is an export that survives the restart.
/// One launch stages its log, exit file and PID file in `REMOTE_RUNS_DIR/<launch id>`, and one watch stages its end
/// files in `REMOTE_RUNS_DIR/watch-<trigger id>`.
pub const REMOTE_RUNS_DIR: &str = "$HOME/charliebot_runs";

/// The process user's ssh directory, `~/.ssh`.
pub fn ssh_dir() -> PathBuf {
  PathBuf::from(paths::expanduser("~")).join(".ssh")
}

/// `~/.ssh/controlmasters` of the process's home.
pub fn control_dir() -> PathBuf {
  ssh_dir().join("controlmasters")
}

/// `dir` created with mode 0700 when it is absent. Its parents get the default mode,
/// and an existing directory at `dir` is kept as it is.
pub fn ensure_control_dir(dir: &Path) -> io::Result<()> {
  if let Some(parent) = dir.parent() {
    std::fs::create_dir_all(parent)?;
  }
  match DirBuilder::new().mode(0o700).create(dir) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
    Err(error) => Err(error),
  }
}

/// The ssh option that names the ControlMaster socket under `control_dir`. A caller that reuses a master another call
/// opened passes this same option, or ssh looks for the socket elsewhere.
pub fn control_path_option(control_dir: &Path) -> String {
  format!("ControlPath={}/%C", paths::display(control_dir))
}

/// The argv that runs `remote_argv` on `host`, reusing the ControlMaster sockets under `control_dir`.
pub fn argv(host: &str, remote_argv: &[&str], control_dir: &Path) -> Vec<String> {
  let options = [
    BATCH_MODE_OPTION.to_string(),
    connect_timeout_option(),
    "ControlMaster=auto".to_string(),
    control_path_option(control_dir),
    format!("ControlPersist={CONTROL_PERSIST_SECONDS}"),
  ];
  let mut argv = vec![SSH_PROGRAM.to_string()];
  for option in options {
    argv.push("-o".to_string());
    argv.push(option);
  }
  argv.push(host.to_string());
  argv.extend(remote_argv.iter().map(|arg| arg.to_string()));
  argv
}

/// The probes' argv for `host` under the process's control directory, which is created 0700 first: ssh fails a probe
/// outright when the ControlPath's parent is missing.
pub fn ssh_cmd(host: &str, remote_argv: &[&str]) -> io::Result<Vec<String>> {
  let dir = control_dir();
  ensure_control_dir(&dir)?;
  Ok(argv(host, remote_argv, &dir))
}

/// The argv that runs `remote_argv` on `host` over a new connection. It names no ControlMaster socket, so the run
/// neither reuses a master that another process owns nor creates one that outlives the run. The held sessions, the
/// CLI's remote launcher and the host-auth probes use it.
///
/// It sets `UpdateHostKeys=no`. A login router that fronts a login pod announces a second host key after each login,
/// and ssh's default (`UpdateHostKeys=yes`) asks the server to prove that key. The proof does not verify, so ssh
/// prints `server gave bad signature for ED25519 key 0` on a healthy login, and a held session that is lost later
/// reports that old line as the reason it ended. With the option, ssh never asks for the proof and prints no such line.
/// The option covers only the keys announced after login: the presented host key is still checked against
/// `known_hosts` as strictly as before.
pub fn fresh_argv(host: &str, remote_argv: &[&str]) -> Vec<String> {
  let mut argv = vec![
    SSH_PROGRAM.to_string(),
    "-T".to_string(),
    "-o".to_string(),
    BATCH_MODE_OPTION.to_string(),
    "-o".to_string(),
    connect_timeout_option(),
    "-o".to_string(),
    "UpdateHostKeys=no".to_string(),
    "-n".to_string(),
    host.to_string(),
  ];
  argv.extend(remote_argv.iter().map(|arg| arg.to_string()));
  argv
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::PermissionsExt;

  use super::*;

  /// The home the control socket directory sits under in these cases.
  const HOME: &str = "/home/user";

  #[test]
  fn argv_builds_the_control_master_command() {
    let control_dir = Path::new(HOME).join(".ssh").join("controlmasters");
    let control = format!("ControlPath={HOME}/.ssh/controlmasters/%C");
    let cases: [(&str, &[&str], Vec<&str>); 3] = [
      ("login.example.test", &["true"], vec!["login.example.test", "true"]),
      (
        "alice@gpu-login.example.test",
        &["squeue", "-u", "alice", "--format=%i %T"],
        vec!["alice@gpu-login.example.test", "squeue", "-u", "alice", "--format=%i %T"],
      ),
      (
        "192.0.2.10",
        &["sh", "-c", "echo 'a b' && exit 3"],
        vec!["192.0.2.10", "sh", "-c", "echo 'a b' && exit 3"],
      ),
    ];
    for (host, remote, tail) in cases {
      let mut expected = vec![
        "ssh",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ControlMaster=auto",
        "-o",
        control.as_str(),
        "-o",
        "ControlPersist=1200",
      ];
      expected.extend(tail);
      assert_eq!(argv(host, remote, &control_dir), expected, "argv for {host}");
    }
  }

  #[test]
  fn fresh_argv_names_no_control_socket() {
    assert_eq!(
      fresh_argv("gpu-box-1", &["true"]),
      [
        "ssh",
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "UpdateHostKeys=no",
        "-n",
        "gpu-box-1",
        "true"
      ]
    );
  }

  #[test]
  fn control_directory_is_0700_and_tolerates_an_existing_one() {
    let home = tempfile::tempdir().expect("a temporary home");
    let dir = home.path().join(".ssh").join("controlmasters");
    ensure_control_dir(&dir).expect("the directory is created");
    let mode = std::fs::metadata(&dir).expect("the directory exists").permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "the control directory is private");
    ensure_control_dir(&dir).expect("an existing directory is kept");
    let blocker = home.path().join("file");
    std::fs::write(&blocker, "").expect("a file to block the path");
    assert!(ensure_control_dir(&blocker).is_err(), "a file in the directory's place is an error");
  }
}
