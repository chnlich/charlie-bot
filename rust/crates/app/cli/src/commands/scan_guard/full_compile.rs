//! The full-workspace compile rule: a direct Cargo compile of this repository's whole workspace must run through
//! `charliebot compile-run`, so two compiles cannot fill the system disk together. The rule reads commands through the
//! same wrapper and shell expansion helpers as the other checkout rules; a command it cannot read passes.

use std::path::{Path, PathBuf};

use charliebot_core::compile_queue::{cargo_workspace, checkout_root};
use charliebot_core::config::ConfigSection;
use charliebot_core::config_section::load_section;
use charliebot_core::home::charliebot_home_dir;
use charliebot_core::remote_run_config::RemoteRunConfig;
use charliebot_core::shell_word;
use charliebot_tasks::land::SELECTED_INTEGRATION_SCRIPT;

use crate::commands::shell_lexer;

use super::checkouts::{self, Run, absolute};
use super::command::base_name;

/// The trigger lifetime the printed command asks for: two hours covers a local full compile with room to spare.
const TRIGGER_MAX_WAIT_SECONDS: u64 = 7200;

/// The refusal of `command` run in `cwd`, or `None` when it is no direct full-workspace compile of the checkout.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  refusal_with(command, cwd, remote_hosts_unset)
}

/// `refusal`, with whether `remote_run.hosts` is unset injected. `None` of the injection means the fact cannot be
/// read, which passes the command.
fn refusal_with(
  command: &str,
  cwd: &str,
  remote_hosts_unset: impl Fn() -> Option<bool>,
) -> Option<String> {
  if !command.contains("cargo") {
    return None;
  }
  let process_env = |name: &str| std::env::var_os(name);
  let runs = checkouts::runs(command, cwd, &process_env).ok()?;
  for run in &runs {
    if run.compile_run {
      continue;
    }
    let Some(cargo) = cargo_compile(&run.argv) else { continue };
    let Some(root) = full_workspace_root(run, cargo.args) else { continue };
    // Only a checkout that carries this script is under the rule.
    if !root.join(SELECTED_INTEGRATION_SCRIPT).is_file() {
      continue;
    }
    if remote_hosts_unset() != Some(true) {
      continue;
    }
    return Some(refusal_text(command, cwd));
  }
  None
}

/// One cargo invocation whose subcommand compiles the workspace.
struct CargoCompile<'a> {
  args: &'a [String],
}

/// The cargo compile invocation of `argv`, skipping a toolchain argument and Cargo's global options.
fn cargo_compile(argv: &[String]) -> Option<CargoCompile<'_>> {
  if argv.first().is_none_or(|word| base_name(word) != "cargo") {
    return None;
  }
  let mut index = 1;
  if argv.get(index).is_some_and(|word| word.starts_with('+') && word.len() > 1) {
    index += 1;
  }
  while let Some(word) = argv.get(index) {
    match word.as_str() {
      "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--offline" | "--frozen" => {
        index += 1
      }
      "--color" | "--config" | "-Z" => index += 2,
      _ if word.starts_with("--color=")
        || word.starts_with("--config=")
        || word.starts_with("-Z") =>
      {
        index += 1
      }
      _ => break,
    }
  }
  let subcommand = argv.get(index)?;
  let compile = match subcommand.as_str() {
    "build" | "b" | "test" | "t" | "bench" => true,
    "nextest" => {
      argv.get(index + 1).is_some_and(|word| matches!(word.as_str(), "run" | "list" | "archive"))
    }
    _ => false,
  };
  if !compile {
    return None;
  }
  let args = if subcommand == "nextest" { index + 2 } else { index + 1 };
  Some(CargoCompile { args: argv.get(args..).unwrap_or(&[]) })
}

/// The checkout whose whole Rust workspace `args` compiles, or `None` when the compile is narrower or cannot be read.
fn full_workspace_root(run: &Run, args: &[String]) -> Option<PathBuf> {
  let args: Vec<&String> = args.iter().take_while(|word| word.as_str() != "--").collect();
  let workspace_option =
    args.iter().any(|word| word.as_str() == "--workspace" || word.as_str() == "--all");
  if !workspace_option && names_package(&args) {
    return None;
  }
  match manifest_path(&args, &run.dir) {
    // A manifest Cargo cannot use means the compile never starts; an unreadable one passes as unreadable.
    Some(ManifestPath::Unknown | ManifestPath::Invalid | ManifestPath::Other) => return None,
    Some(ManifestPath::Workspace(root)) => return Some(root),
    Some(ManifestPath::Member(root)) if workspace_option => return Some(root),
    Some(ManifestPath::Member(_)) => return None,
    None => {}
  }
  if workspace_option {
    return checkout_root(Path::new(&run.dir));
  }
  let root = checkout_root(Path::new(&run.dir))?;
  same_path(Path::new(&run.dir), &cargo_workspace(&root)).then_some(root)
}

/// Whether the cargo arguments name a package.
fn names_package(args: &[&String]) -> bool {
  args.iter().any(|word| {
    word.as_str() == "-p"
      || word.as_str() == "--package"
      || word.starts_with("--package=")
      || (word.starts_with("-p") && word.len() > 2 && !word.starts_with("--"))
  })
}

/// What the last `--manifest-path` names.
enum ManifestPath {
  /// The value cannot be read as a path.
  Unknown,
  /// A path that is no existing workspace manifest, so cargo stops before compiling.
  Invalid,
  /// Another existing manifest outside this checkout's Rust workspace.
  Other,
  /// A member manifest of this checkout's Rust workspace.
  Member(PathBuf),
  /// The workspace manifest of this checkout.
  Workspace(PathBuf),
}

/// The last `--manifest-path`, or `None` when the command names none.
fn manifest_path(args: &[&String], dir: &str) -> Option<ManifestPath> {
  let mut value: Option<&str> = None;
  let mut missing = false;
  let mut index = 0;
  while index < args.len() {
    let word = args[index];
    if word == "--manifest-path" {
      match args.get(index + 1) {
        Some(next) => {
          value = Some(next.as_str());
          missing = false;
          index += 1;
        }
        None => missing = true,
      }
    } else if let Some(next) = word.strip_prefix("--manifest-path=") {
      value = Some(next);
      missing = false;
    }
    index += 1;
  }
  if missing {
    return Some(ManifestPath::Unknown);
  }
  let value = value?;
  let Some(path) = absolute(value, dir).map(PathBuf::from) else {
    return Some(ManifestPath::Unknown);
  };
  if !path.is_file() {
    return Some(ManifestPath::Invalid);
  }
  let Some(root) = checkout_root(path.parent()?) else { return Some(ManifestPath::Other) };
  let workspace = cargo_workspace(&root);
  if same_path(&path, &workspace.join("Cargo.toml")) {
    Some(ManifestPath::Workspace(root))
  } else if path.starts_with(&workspace) && workspace.join("Cargo.toml").is_file() {
    Some(ManifestPath::Member(root))
  } else {
    Some(ManifestPath::Other)
  }
}

/// Whether two paths name the same file or directory, resolving the filesystem links that exist.
fn same_path(one: &Path, other: &Path) -> bool {
  fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
  }
  canonical(one) == canonical(other)
}

/// Whether the host configuration has no build hosts. An unreadable fact is `None`, which passes the command.
fn remote_hosts_unset() -> Option<bool> {
  let home = charliebot_home_dir().ok()?;
  let section = ConfigSection::of::<RemoteRunConfig>(&[]);
  let value = load_section(&home, &section).ok()?;
  value.downcast_ref::<RemoteRunConfig>().map(|remote| remote.hosts.is_empty())
}

/// The refusal and its two copyable replacements. The final newline keeps the hook's closing sentence off the second
/// command's line.
fn refusal_text(command: &str, cwd: &str) -> String {
  let compile = compile_form(command);
  // `tee` keeps the output in the trigger's own log as well. `pipefail` keeps the compile's exit code, and the echo
  // names the /tmp log in that trigger log.
  let logged = format!(
    "log=/tmp/charliebot-compile.$$.log; echo \"compile log: $log\"; set -o pipefail; {compile} 2>&1 | tee \"$log\""
  );
  let trigger = format!(
    "charliebot session trigger --cwd {} --max-wait {TRIGGER_MAX_WAIT_SECONDS} --message {} --cmd {}",
    shell_word::quoted_if_needed(cwd),
    shell_word::quoted_if_needed("compile the workspace"),
    shell_word::quoted(&logged)
  );
  format!(
    "a direct full-workspace compile can fill the system disk when another compile runs beside it. Run it through \
     the host's compile queue:\n{compile}\nOr start it detached and wake this session when it ends (output goes to a \
     log under /tmp):\n{trigger}\n"
  )
}

/// `command` under the compile queue: a prefix for one simple command, else `bash -c` so quotes, a `cd` and pipes
/// keep their meaning.
fn compile_form(command: &str) -> String {
  let command = command.trim();
  let simple = shell_lexer::commands(command).is_ok_and(|commands| {
    commands.len() == 1 && shell_lexer::command_start(&commands[0].words) == Some(0)
  }) && !command.starts_with(['(', '{']);
  if simple {
    format!("charliebot compile-run -- {command}")
  } else {
    format!("charliebot compile-run -- bash -c {}", shell_word::quoted(command))
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  /// A CharlieBot-shaped checkout: a git marker, the Rust workspace root and the selected-integration script.
  fn checkout(root: &Path) -> PathBuf {
    let rust = root.join("rust");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(SELECTED_INTEGRATION_SCRIPT).parent().unwrap()).unwrap();
    fs::write(root.join(SELECTED_INTEGRATION_SCRIPT), "").unwrap();
    fs::create_dir_all(rust.join("crates").join("one")).unwrap();
    fs::write(rust.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(rust.join("crates").join("one").join("Cargo.toml"), "[package]\n").unwrap();
    rust
  }

  fn verdict(command: &str, cwd: &Path) -> Option<String> {
    refusal_with(command, &cwd.display().to_string(), || Some(true))
  }

  #[test]
  fn full_workspace_forms_are_refused_and_every_replacement_passes() {
    let directory = tempfile::tempdir().unwrap();
    let rust = checkout(directory.path());
    let root = directory.path();
    let forms: [(&str, &Path); 21] = [
      ("cargo test --workspace -p charliebot-cli", &rust),
      ("cargo build --package=charliebot-cli --all", &rust),
      ("cargo test --workspace --locked", root),
      ("cargo b --workspace", root),
      ("cargo t --workspace", root),
      ("cargo +stable build --workspace", root),
      ("cargo bench --all", root),
      ("cargo nextest run --workspace", root),
      ("cargo nextest list --workspace", root),
      ("cargo nextest archive --workspace", root),
      ("env CPATH=/usr/include cargo test --workspace", root),
      ("CPATH=/usr/include cargo test --workspace", root),
      ("timeout 600 cargo test --workspace", root),
      ("bash -c 'cargo test --workspace'", root),
      ("cargo test", &rust),
      ("cargo test --manifest-path Cargo.toml", &rust),
      ("cargo test --manifest-path rust/Cargo.toml", root),
      ("cargo test --workspace -- 'exact test'", root),
      ("cargo test -- -p test-name-filter", &rust),
      ("cargo test --manifest-path rust/crates/one/Cargo.toml --workspace", root),
      ("cd rust && cargo test --workspace --locked | tail -5", root),
    ];
    for (command, cwd) in forms {
      let reason = verdict(command, cwd).unwrap_or_else(|| panic!("{command} is refused"));
      assert!(reason.contains("system disk"), "{reason}");
      let compile = reason.lines().nth(1).unwrap();
      let trigger = reason.lines().nth(3).unwrap();
      assert!(compile.starts_with("charliebot compile-run -- "), "{compile}");
      assert!(trigger.starts_with("charliebot session trigger "), "{trigger}");
      assert!(trigger.contains("/tmp/charliebot-compile."), "{trigger}");
      assert!(verdict(compile, cwd).is_none(), "the compile replacement passes: {compile}");
      assert!(verdict(trigger, cwd).is_none(), "the trigger replacement passes: {trigger}");
    }
  }

  #[test]
  fn narrower_or_noncompiling_cargo_commands_pass() {
    let directory = tempfile::tempdir().unwrap();
    let rust = checkout(directory.path());
    for command in [
      "cargo fmt --check",
      "cargo check --workspace --locked",
      "cargo clippy --workspace --all-targets --locked",
      "cargo metadata --no-deps",
      "cargo test -p charliebot-cli --locked",
      "cargo test --package charliebot-cli",
      "cargo nextest list -p charliebot-cli",
      "cargo test --manifest-path rust/crates/one/Cargo.toml -- --workspace",
    ] {
      assert!(verdict(command, &rust).is_none(), "{command}");
    }
  }

  #[test]
  fn commands_under_compile_run_and_unreadable_commands_pass() {
    let directory = tempfile::tempdir().unwrap();
    checkout(directory.path());
    for command in [
      "charliebot compile-run -- cargo test --workspace --locked",
      "charliebot compile-run -- bash -c 'cargo test --workspace | tail -5'",
      "cargo test --workspace --manifest-path \"$UNKNOWN\"",
    ] {
      assert!(verdict(command, directory.path()).is_none(), "{command}");
    }
  }

  #[test]
  fn build_hosts_or_a_checkout_without_the_script_pass() {
    let directory = tempfile::tempdir().unwrap();
    let rust = checkout(directory.path());
    let command = "cargo test --workspace";
    assert!(refusal_with(command, &rust.display().to_string(), || Some(false)).is_none());
    assert!(refusal_with(command, &rust.display().to_string(), || None).is_none());
    fs::remove_file(directory.path().join(SELECTED_INTEGRATION_SCRIPT)).unwrap();
    assert!(verdict(command, directory.path()).is_none());
  }

  #[test]
  fn a_command_without_cargo_reads_no_configuration() {
    let reads = AtomicUsize::new(0);
    let directory = tempfile::tempdir().unwrap();
    assert!(
      refusal_with("echo hello", &directory.path().display().to_string(), || {
        reads.fetch_add(1, Ordering::SeqCst);
        Some(true)
      })
      .is_none()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
  }
}
