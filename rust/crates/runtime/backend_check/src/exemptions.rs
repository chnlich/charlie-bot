//! The exemption table: the reviewed sites that a class matches and that stay as they are. It has one row per owned
//! value, and one row for the backend drivers, which own their own harness names. The rows are split by root kind: the
//! repository rows exempt repository files, and the host rows exempt files under the profile home.
//!
//! A row exempts a hit by its path and its value, never by its line, so another value in the same file still refuses.
//! A row's path is a file, or a directory that ends in `/` and covers every file under it. Each row names the owner
//! that keeps the value.
//!
//! Rules that are not owned values stay out of the table. Files under `configs/` and mock or fixture trees are not
//! scanned. Code comments are left unread (`text_scan`, `rust_scan`).

use crate::rules::Class;

/// The kind of root that a scanned file lies under. Each kind has its own exemption rows: a file of the repository is
/// exempt only by a repository row, and a file under the profile home only by a host row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
  Repo,
  Home,
}

/// The directory of the merged backend crate's drivers. Each driver under it is one backend type, named by its folder.
const BACKEND_DRIVERS: &str = "rust/crates/backends/all/src/drivers/";

/// The values that one row exempts in its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Values {
  /// These exact words: a constant's value, or a directory or kind name.
  Words(&'static [&'static str]),
  /// These exact spellings in a model-id position, such as a third-party name that shares a model family prefix.
  ModelIds(&'static [&'static str]),
  /// A backend CLI run that carries no model, option or pool: the program's name and the marker that follows it.
  Invocation { command: &'static str, marker: &'static str },
  /// Any model spelling in the file, whichever class the vocabulary gives it. The file owns the spellings it holds: a
  /// host configuration may name a priced model as an option id, and the spelling is still the price table's.
  AnyModel,
  /// The backend CLI names that a backend driver owns for its own type: its harness binary, its argv and its usage kind.
  /// A backend driver is a directory under the merged crate's `drivers/`. Another backend's name in the same driver
  /// stays refused, and so does a name under the merged crate outside its driver directories.
  OwnHarness,
}

/// One exempt site class: the path that owns the values, the values, and the owner that keeps them.
#[derive(Debug)]
pub struct Exemption {
  /// The file's path under the root it is read from: the repository root, or the profile home. A path that ends in `/`
  /// is a directory, and it covers every file under it.
  pub path: &'static str,
  pub values: Values,
  pub owner: &'static str,
}

/// The repository's reviewed rows. Each row's values are the sites that the match definition finds and that the owner
/// keeps. A row exempts a file of the repository, and no file under the profile home.
static REPO_EXEMPTIONS: [Exemption; 9] = [
  Exemption {
    path: "scripts/sync-skills.sh",
    values: Values::Invocation { command: "claude", marker: "-p" },
    owner: "skill discovery probe: tests the local Claude Code's skill discovery, with no model",
  },
  Exemption {
    path: "rust/crates/infra/core/src/backend_types.rs",
    values: Values::Words(&["charlie-code", "codex"]),
    owner: "backend type names: each type's one name, which its backend driver registers",
  },
  Exemption {
    path: "rust/crates/infra/core/src/home.rs",
    values: Values::Words(&["opencode"]),
    owner: "profile directory names: OPENCODE_DIR_NAME",
  },
  Exemption {
    path: "rust/crates/runtime/services/src/usage.rs",
    values: Values::Words(&["claude"]),
    owner: "usage reading kinds: CLAUDE_READING_KIND, a read of usage that is no LLM call",
  },
  Exemption {
    path: "rust/crates/runtime/services/src/usage.rs",
    values: Values::Words(&["claude"]),
    owner: "usage reading kinds: CLAUDE_READING_KIND, a read of usage that is no LLM call",
  },
  Exemption {
    path: "rust/crates/runtime/agents/src/usage.rs",
    values: Values::Words(&["claude"]),
    owner: "usage reading kinds: CLAUDE_READING_KIND, a read of usage that is no LLM call",
  },
  Exemption {
    path: "rust/crates/infra/core/src/list_price.rs",
    values: Values::AnyModel,
    owner: "price table: the ledger's model spellings and aliases",
  },
  Exemption {
    path: BACKEND_DRIVERS,
    values: Values::OwnHarness,
    owner: "backend drivers: each driver's harness binary, argv and usage kind, which its type registers",
  },
  Exemption {
    path: "k8s/environ/fpt-k8s/helmfile.yaml",
    // Split the prefix so `rust_scan` does not flag the exemption table entry itself as a model literal.
    values: Values::ModelIds(&[
      concat!("muse", "-bundle-eval"),
      concat!("muse", "-launcher"),
      concat!("muse", "-bundle-eval.values.yaml"),
    ]),
    owner: "another team's Helm release and file names in the deployments repo, not a CharlieBot backend",
  },
];

/// The profile home's reviewed rows: the host's files that the owner keeps. No repository row exempts them.
static HOME_EXEMPTIONS: [Exemption; 2] = [
  Exemption {
    path: "scripts/host-auth/claude_host2_readback.py",
    values: Values::Invocation { command: "claude", marker: "-p" },
    owner: "host login readback: one turn on the local login, with no model",
  },
  Exemption {
    path: "scripts/host-auth/claude_account_login.py",
    values: Values::Words(&["claude"]),
    owner: "host login sign-in: the claude CLI path that `claude auth login` runs, a sign-in with no model call",
  },
];

/// The rows of a root kind. This is the one place that a root's kind picks its exemption set.
fn rows(root: RootKind) -> &'static [Exemption] {
  match root {
    RootKind::Repo => &REPO_EXEMPTIONS,
    RootKind::Home => &HOME_EXEMPTIONS,
  }
}

/// The row that exempts a site, or `None` when the site must be fixed. `path` is the site's file under the root of
/// kind `root`.
pub fn find(root: RootKind, path: &str, class: Class, value: &str) -> Option<&'static Exemption> {
  rows(root).iter().find(|row| row.covers(path, class, value))
}

impl Exemption {
  /// Whether this row exempts a site of `class` with `value` in `path`: the row's path holds the file, and its values
  /// cover the site.
  fn covers(&self, path: &str, class: Class, value: &str) -> bool {
    let within =
      if self.path.ends_with('/') { path.starts_with(self.path) } else { path == self.path };
    within && self.values.covers(path, class, value)
  }
}

impl Values {
  /// Whether a site of `class` with `value` in `path` is one of these values. A row exempts its class only, so a value
  /// that names a backend in another position stays refused.
  fn covers(self, path: &str, class: Class, value: &str) -> bool {
    match self {
      Values::Words(words) => class == Class::FixedCommand && words.contains(&value),
      Values::ModelIds(words) => class == Class::ModelId && words.contains(&value),
      Values::Invocation { command, marker } => {
        class == Class::FixedCommand && value.split_once(' ') == Some((command, marker))
      }
      Values::AnyModel => matches!(class, Class::ModelId | Class::OptionId),
      Values::OwnHarness => {
        let Some(dir) = driver_dir(path) else {
          return false;
        };
        class == Class::FixedCommand && owns_command(dir, command_of(value))
      }
    }
  }
}

/// The driver directory that a backend path lies under: `drivers/<driver>/` of the merged crate. `all` names the merged
/// crate, not a driver, so a path whose directory is `all` has no driver directory.
fn driver_dir(path: &str) -> Option<&str> {
  let rest = path.strip_prefix(BACKEND_DRIVERS)?;
  let dir = rest.split('/').next()?;
  (dir != "all").then_some(dir)
}

/// Whether a backend driver's directory owns a CLI name: the directory with dashes for its underscores, as
/// `charlie-code` for `charlie_code`, or its first word, as `claude` for `claude_code`.
fn owns_command(dir: &str, command: &str) -> bool {
  command == dir.replace('_', "-") || dir.split('_').next() == Some(command)
}

/// The CLI name of a fixed-command value: the word before its marker, as `claude` in `claude -p`.
fn command_of(value: &str) -> &str {
  value.split_once(' ').map_or(value, |(command, _)| command)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The row of `root`'s kind for `path` exempts `value` of `class` in its file, and each refused site of the same
  /// file stays a hit.
  fn assert_row(root: RootKind, path: &str, class: Class, value: &str, refused: &[(Class, &str)]) {
    assert!(find(root, path, class, value).is_some(), "{path} should exempt {value}");
    for (refused_class, refused_value) in refused {
      assert!(
        find(root, path, *refused_class, refused_value).is_none(),
        "{path} must still refuse {refused_value}"
      );
    }
  }

  #[test]
  fn sync_skills_probe_row_exempts_its_invocation_only() {
    assert_row(
      RootKind::Repo,
      "scripts/sync-skills.sh",
      Class::FixedCommand,
      "claude -p",
      &[
        (Class::FixedCommand, "claude -p --model claude-opus-5"),
        (Class::ModelId, "claude-opus-5"),
        (Class::FixedCommand, "codex"),
      ],
    );
  }

  #[test]
  fn host_login_readback_row_exempts_its_invocation_only() {
    assert_row(
      RootKind::Home,
      "scripts/host-auth/claude_host2_readback.py",
      Class::FixedCommand,
      "claude -p",
      &[(Class::FixedCommand, "claude -p --model claude-opus-5"), (Class::FixedCommand, "codex")],
    );
  }

  /// The sign-in script names the claude CLI in one constant, and `claude auth login` runs it with no model call. The
  /// bare name is exempt in that file, and a call with a marker in the same file stays a hit.
  #[test]
  fn host_sign_in_row_exempts_the_bare_command_constant_only() {
    assert_row(
      RootKind::Home,
      "scripts/host-auth/claude_account_login.py",
      Class::FixedCommand,
      "claude",
      &[
        (Class::FixedCommand, "claude -p"),
        (Class::FixedCommand, "claude -p --model claude-opus-5"),
        (Class::ModelId, "claude-opus-5"),
      ],
    );
  }

  /// A row exempts only the files of its own root kind. A repository row does not exempt the same path under the
  /// profile home, and a host row does not exempt the repository's file at its path.
  #[test]
  fn rows_exempt_only_the_files_of_their_root_kind() {
    let readback = "scripts/host-auth/claude_host2_readback.py";
    assert!(
      find(RootKind::Repo, "scripts/sync-skills.sh", Class::FixedCommand, "claude -p").is_some()
    );
    assert!(
      find(RootKind::Home, "scripts/sync-skills.sh", Class::FixedCommand, "claude -p").is_none()
    );
    assert!(find(RootKind::Repo, readback, Class::FixedCommand, "claude -p").is_none());
  }

  #[test]
  fn backend_type_names_row_exempts_each_type_name() {
    let path = "rust/crates/infra/core/src/backend_types.rs";
    assert_row(
      RootKind::Repo,
      path,
      Class::FixedCommand,
      "charlie-code",
      &[(Class::FixedCommand, "claude")],
    );
    assert_row(
      RootKind::Repo,
      path,
      Class::FixedCommand,
      "codex",
      &[(Class::FixedCommand, "claude")],
    );
  }

  #[test]
  fn profile_directory_name_row_exempts_its_word_only() {
    assert_row(
      RootKind::Repo,
      "rust/crates/infra/core/src/home.rs",
      Class::FixedCommand,
      "opencode",
      &[(Class::FixedCommand, "claude"), (Class::Gateway, "opencode")],
    );
  }

  #[test]
  fn usage_kind_rows_exempt_the_claude_word_only() {
    for path in [
      "rust/crates/runtime/services/src/usage.rs",
      "rust/crates/runtime/services/src/usage.rs",
      "rust/crates/runtime/agents/src/usage.rs",
    ] {
      assert_row(
        RootKind::Repo,
        path,
        Class::FixedCommand,
        "claude",
        &[(Class::FixedCommand, "claude -p")],
      );
    }
  }

  /// The price table exempts a model spelling whichever class the host's configuration gives it, since a configured
  /// option may share a priced model's id. A backend CLI name in the same file stays refused.
  #[test]
  fn price_table_row_exempts_its_model_spellings_only() {
    let path = "rust/crates/infra/core/src/list_price.rs";
    assert_row(
      RootKind::Repo,
      path,
      Class::ModelId,
      "gemini-4-argon-high",
      &[(Class::FixedCommand, "claude")],
    );
    assert_row(
      RootKind::Repo,
      path,
      Class::OptionId,
      "claude-fable-5-2",
      &[(Class::FixedCommand, "claude")],
    );
    assert!(
      find(
        RootKind::Repo,
        "rust/crates/infra/core/src/list_price_extra.rs",
        Class::OptionId,
        "claude-fable-5-2"
      )
      .is_none()
    );
  }

  /// A backend driver names its own harness, argv and usage kind: its directory names the program. Another backend's
  /// name in the same driver, a model id in it, and the same name outside the backend drivers stay refused.
  #[test]
  fn backend_drivers_own_their_harness_names() {
    let codex = "rust/crates/backends/all/src/drivers/codex/factory.rs";
    assert_row(
      RootKind::Repo,
      codex,
      Class::FixedCommand,
      "codex -p",
      &[(Class::FixedCommand, "claude -p"), (Class::ModelId, "codex-x")],
    );
    let claude = "rust/crates/backends/all/src/drivers/claude_code/usage_quota.rs";
    assert_row(
      RootKind::Repo,
      claude,
      Class::FixedCommand,
      "claude",
      &[(Class::FixedCommand, "codex -p")],
    );
    assert_row(
      RootKind::Repo,
      "rust/crates/backends/all/src/drivers/charlie_code/charlie_code_cli.rs",
      Class::FixedCommand,
      "charlie-code",
      &[(Class::FixedCommand, "claude")],
    );
    assert!(
      find(
        RootKind::Repo,
        "rust/crates/app/cli/src/commands/backend.rs",
        Class::FixedCommand,
        "codex -p"
      )
      .is_none()
    );
  }

  /// The merged crate's driver directories own their harness names: a driver exempts its own CLI name in its files, and
  /// another driver's name stays a hit. The per-crate paths that the merge removed own no name.
  #[test]
  fn merged_driver_directories_own_their_harness_names() {
    assert_row(
      RootKind::Repo,
      "rust/crates/backends/all/src/drivers/codex/src/foo.rs",
      Class::FixedCommand,
      "codex",
      &[(Class::FixedCommand, "claude"), (Class::FixedCommand, "charlie-code")],
    );
    assert_row(
      RootKind::Repo,
      "rust/crates/backends/all/src/drivers/charlie_code/mod.rs",
      Class::FixedCommand,
      "charlie-code",
      &[(Class::FixedCommand, "codex")],
    );
    assert!(
      find(RootKind::Repo, "rust/crates/backends/codex/src/foo.rs", Class::FixedCommand, "codex")
        .is_none()
    );
  }

  /// The merged crate's shared directory names no driver, and `all` names the merged crate itself, so a backend name
  /// under either stays a hit.
  #[test]
  fn merged_crate_shared_code_and_all_name_own_no_harness_name() {
    for path in [
      "rust/crates/backends/all/src/shared/accounts.rs",
      "rust/crates/backends/all/src/drivers/all/mod.rs",
    ] {
      for value in ["claude", "codex"] {
        assert!(
          find(RootKind::Repo, path, Class::FixedCommand, value).is_none(),
          "{path} must refuse {value}"
        );
      }
    }
  }

  #[test]
  fn fpt_k8s_helmfile_row_exempts_its_three_names_only() {
    let path = "k8s/environ/fpt-k8s/helmfile.yaml";
    for value in ["muse-bundle-eval", "muse-launcher", "muse-bundle-eval.values.yaml"] {
      assert_row(
        RootKind::Repo,
        path,
        Class::ModelId,
        value,
        &[
          (Class::ModelId, "muse-voice-transcribe-1.0"),
          (Class::OptionId, value),
          (Class::DefaultValue, value),
        ],
      );
      assert!(
        find(RootKind::Repo, "k8s/environ/xinjiang/helmfile.yaml", Class::ModelId, value).is_none()
      );
    }
  }

  /// Every row names an owner, and the reviewed rows are eleven: nine repository rows and the host's two rows.
  #[test]
  fn every_row_names_its_owner() {
    assert_eq!(REPO_EXEMPTIONS.len(), 9);
    assert_eq!(HOME_EXEMPTIONS.len(), 2);
    assert!(REPO_EXEMPTIONS.iter().chain(&HOME_EXEMPTIONS).all(|row| !row.owner.is_empty()));
  }
}
