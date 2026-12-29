//! The config files a switch moves: the target's `--check-config` against an export of its commit, the backup of the
//! home's configuration file, the staged replacement of that file, and the home view a `--config FILE` check reads.
//! Each works on the file in use, `config.star` or `config.yaml`, so a switch adds and removes no configuration file.
//! Every replacement is a rename inside the home directory, so a reader sees the old file or the new one, never a part.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};

use anyhow::{Context as _, Result, bail};
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::source::config_file_name;
use charliebot_core::fsutil;
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_core::server_flags::CHECK_CONFIG_FLAG;
use tempfile::Builder;

use super::common::{exact, failed};

/// `config-check REPO COMMIT HOME BINARY`: exports COMMIT of REPO to a temporary tree and runs BINARY's
/// `--check-config` on HOME with that tree as its repository. A refusal prints its text and exits 1.
pub fn check(args: &[OsString]) -> Result<(), CliExit> {
  let [repo, commit, home, binary] = exact::<4>(args)?;
  match check_config(&repo, &commit, Path::new(&home), &binary) {
    Ok(()) => Ok(()),
    Err(text) => {
      println!("{text}");
      exit(1);
    }
  }
}

fn check_config(repo: &str, commit: &str, home: &Path, binary: &str) -> Result<(), String> {
  // In memory, like every temporary file of a switch: a switch writes nothing to the on-disk temporary directory.
  let tree = tempfile::tempdir_in("/dev/shm")
    .map_err(|error| format!("cannot create a directory for the export of {commit}: {error}"))?;
  let outcome = export_commit(repo, commit, tree.path())
    .map_err(|_| format!("cannot export {commit} from {repo}"))
    .and_then(|()| run_check_config(binary, home, tree.path()));
  let tree_path = tree.path().to_path_buf();
  tree
    .close()
    .map_err(|error| format!("cannot remove the export {}: {error}", tree_path.display()))?;
  outcome
}

/// Unpacks COMMIT's tree of REPO into TREE: `git archive | tar -x`, both steps required.
fn export_commit(repo: &str, commit: &str, tree: &Path) -> Result<()> {
  let mut archive = Command::new(GIT_PROGRAM)
    .args(["-C", repo, "archive", "--format=tar", commit])
    .stdout(Stdio::piped())
    .spawn()
    .context("run git archive")?;
  let pipe = archive.stdout.take().context("the git archive pipe")?;
  let unpacked =
    Command::new("tar").arg("-x").arg("-C").arg(tree).stdin(pipe).status().context("run tar")?;
  let archived = archive.wait().context("wait for git archive")?;
  if !(archived.success() && unpacked.success()) {
    bail!("export of {commit} failed");
  }
  Ok(())
}

/// Runs BINARY's `--check-config` with HOME as the home and TREE as the repository. Its output, when it refuses, is the
/// text a caller prints.
fn run_check_config(binary: &str, home: &Path, tree: &Path) -> Result<(), String> {
  let output = Command::new(binary)
    .arg(CHECK_CONFIG_FLAG)
    .env(CHARLIEBOT_HOME_ENV, home)
    .env(REPO_ROOT_ENV, tree)
    .output()
    .map_err(|error| format!("cannot run {binary}: {error}"))?;
  if output.status.success() {
    return Ok(());
  }
  let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
  text.push_str(&String::from_utf8_lossy(&output.stderr));
  Err(text.trim_end_matches('\n').to_string())
}

/// `config-backup HOME`: copies HOME's configuration file to a new file in HOME, created exclusively, and prints the copy's
/// path. The copy takes the config's permissions.
pub fn backup(args: &[OsString]) -> Result<(), CliExit> {
  let [home] = exact::<1>(args)?;
  let path = backup_config(Path::new(&home)).map_err(failed)?;
  println!("{}", path.display());
  Ok(())
}

fn backup_config(home: &Path) -> Result<PathBuf> {
  let name = config_file_name(home);
  let path = new_file_in(home, &format!(".{name}.switch-backup."))?;
  fs::copy(home.join(name), &path).with_context(|| format!("copy {name} to the backup"))?;
  Ok(path)
}

/// `config-replace SOURCE HOME`: replaces HOME's configuration file with a copy of SOURCE, staged in HOME and renamed over
/// it.
pub fn replace(args: &[OsString]) -> Result<(), CliExit> {
  let [source, home] = exact::<2>(args)?;
  replace_config(Path::new(&source), Path::new(&home)).map_err(failed)
}

fn replace_config(source: &Path, home: &Path) -> Result<()> {
  // The sibling starts owner-only; the copy then sets the source's bits, which the replaced file keeps.
  let name = config_file_name(home);
  fsutil::atomic_build_mode(&home.join(name), 0o600, |staged| {
    fs::copy(source, staged).map(drop).with_context(|| format!("copy the new {name}"))
  })
}

/// `config-view CONFIG_FILE HOME WORK`: the home a `--config` check reads. CONFIG_FILE must be of the format HOME uses
/// (`.star` or `.yaml`). WORK/target-<name> is a copy of it, where <name> is HOME's configuration file, WORK/target-home
/// links each other entry of HOME, and its <name> links the copy. Prints the view's path.
pub fn view(args: &[OsString]) -> Result<(), CliExit> {
  let [config, home, work] = exact::<3>(args)?;
  let target =
    target_home(Path::new(&config), Path::new(&home), Path::new(&work)).map_err(failed)?;
  println!("{}", target.display());
  Ok(())
}

fn target_home(config: &Path, home: &Path, work: &Path) -> Result<PathBuf> {
  let home = fs::canonicalize(home).with_context(|| format!("resolve {}", home.display()))?;
  let name = config_file_name(&home);
  let format = Path::new(name).extension();
  if config.extension() != format {
    bail!(
      "--config {}: the home {} uses {name}, so pass a .{} file",
      config.display(),
      home.display(),
      format.unwrap_or_default().to_string_lossy()
    );
  }
  let copy = work.join(format!("target-{name}"));
  fs::copy(config, &copy).with_context(|| format!("copy {}", config.display()))?;
  let target = work.join("target-home");
  fs::create_dir(&target).with_context(|| format!("create {}", target.display()))?;
  for entry in fs::read_dir(&home).with_context(|| format!("read {}", home.display()))? {
    let entry = entry?;
    if entry.file_name() == name {
      continue;
    }
    symlink(entry.path(), target.join(entry.file_name())).context("link a home entry")?;
  }
  symlink(&copy, target.join(name)).context("link the target config")?;
  Ok(target)
}

/// A new, empty file in DIR whose name is PREFIX and eight random characters.
fn new_file_in(dir: &Path, prefix: &str) -> Result<PathBuf> {
  let (_, path) = Builder::new()
    .prefix(prefix)
    .rand_bytes(8)
    .tempfile_in(dir)
    .with_context(|| format!("create a file in {}", dir.display()))?
    .keep()
    .with_context(|| format!("keep a file in {}", dir.display()))?;
  Ok(path)
}

#[cfg(test)]
mod tests {
  use std::fs::{self, Permissions};
  use std::os::unix::fs::PermissionsExt as _;

  use charliebot_core::config::CONFIG_FILENAME;

  use super::*;

  #[test]
  fn replace_takes_the_source_content_and_mode_and_leaves_no_sibling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("source.yaml");
    let home = dir.path().join("home");
    fs::create_dir(&home).expect("home directory");
    fs::write(&source, "new: true\n").expect("source");
    fs::set_permissions(&source, Permissions::from_mode(0o644)).expect("source mode");
    let config = home.join(CONFIG_FILENAME);
    fs::write(&config, "old: true\n").expect("old config");
    fs::set_permissions(&config, Permissions::from_mode(0o600)).expect("old config mode");

    replace_config(&source, &home).expect("replace");

    assert_eq!(fs::read_to_string(&config).expect("read config"), "new: true\n");
    assert_eq!(fs::metadata(&config).expect("config metadata").permissions().mode() & 0o777, 0o644);
    assert_eq!(fs::read_dir(&home).expect("list home").count(), 1);
  }
}
