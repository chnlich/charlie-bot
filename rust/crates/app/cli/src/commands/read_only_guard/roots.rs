//! The Grep and Glob rule of a lookup run (`read-only-guard --lookups`): a search whose root is the session
//! store, a `paths.workspace_dirs` directory, or a directory above one of them is refused, since it reads far
//! more than the question needs and can run to the tool's own time limit. Each refusal names the bounded roots
//! to search instead. The root is the directory the tool really searches: the fixed leading directory of an
//! absolute Glob pattern, which overrides `path`; else the call's `path`; else the hook's working directory.
//! Whitespace around it, `~`, `..`, a trailing slash and a symbolic link do not hide it, since the root is expanded, folded and resolved before the compare. The wide directories come
//! from the host configuration as the scan guard reads them; when it cannot be read, the user's home directory
//! and the directories above it stay refused.

use std::path::{Path, PathBuf};

use charliebot_core::config::{ConfigSection, PathsConfig, sessions_dir_in};
use charliebot_core::config_section::load_section;
use charliebot_core::event_types;
use charliebot_core::home::{charliebot_home_dir, process_home_dir};
use charliebot_core::paths;
use serde_json::{Map, Value};

use crate::commands::hook_io;

/// The refusal's second sentence: the bounded roots a lookup searches instead.
const REASON: &str = "The search root is the session store, a workspace directory or a directory above one of \
  them. Search one session's directory, one repository, `charliebot session find <text>` or \
  `charliebot git-read <repository> grep` instead";

/// One directory a Grep or Glob call may not search from, in its written and resolved forms. A root refuses
/// when it is the directory or one above it in either form, so a symbolic link in the root's path cannot hide
/// the directory it reaches.
pub(super) struct Wide {
  written: PathBuf,
  resolved: PathBuf,
}

impl Wide {
  fn new(dir: &str) -> Wide {
    let path = Path::new(dir);
    Wide { written: path.to_path_buf(), resolved: paths::realpath(path) }
  }
}

/// The directories this host refuses as a Grep or Glob root: the session store and each
/// `paths.workspace_dirs` entry of the profile home's configuration.
pub(super) fn wide_dirs() -> Vec<Wide> {
  let profile = charliebot_home_dir().ok();
  let workspaces = profile.as_ref().and_then(|home| workspace_dirs(home).ok());
  assemble(profile.as_deref(), workspaces, &process_home_dir())
}

/// The wide directories of one resolution: `profile` gives the session store, `workspaces` the configured
/// directories, and `user_home` ensures that even with a profile on another volume the home and
/// the directories above it stay refused. Each directory is kept absolute and folded; a relative one names
/// nothing the compare can reach.
fn assemble(
  profile: Option<&Path>,
  workspaces: Option<Vec<String>>,
  user_home: &Path,
) -> Vec<Wide> {
  let mut dirs = Vec::new();
  if let Some(home) = profile {
    dirs.push(sessions_dir_in(home).to_string_lossy().into_owned());
  }
  dirs.extend(workspaces.unwrap_or_default());
  dirs.push(user_home.to_string_lossy().into_owned());
  dirs
    .iter()
    .filter(|dir| dir.starts_with('/'))
    .filter_map(|dir| hook_io::absolute_file_path(dir, None))
    .map(|dir| Wide::new(&dir))
    .collect()
}

/// The `paths.workspace_dirs` of the profile home's configuration, each `~`-expanded and folded. An unreadable
/// file or section is `Err`.
fn workspace_dirs(home: &Path) -> Result<Vec<String>, String> {
  let value = load_section(home, &ConfigSection::of::<PathsConfig>(&[]))
    .map_err(|error| error.to_string())?;
  let config = value.downcast_ref::<PathsConfig>().expect("the paths section parses as its model");
  Ok(
    config
      .workspace_dirs
      .iter()
      .map(|dir| {
        let expanded = paths::expanduser(dir);
        hook_io::absolute_file_path(&expanded, None).unwrap_or(expanded)
      })
      .collect(),
  )
}

/// The refusal reason of a Grep or Glob call, or `None` when its search root stays bounded. `wide` comes from
/// [`wide_dirs`]; the argument keeps the rule testable without the host's configuration.
pub(super) fn refusal(tool: &str, event: &Value, wide: &[Wide]) -> Result<Option<String>, String> {
  let cwd = hook_cwd(tool, event)?;
  let word = root_word(tool, event, &cwd)?;
  // A link to a session followed by .. reaches the store even from outside the profile.
  let joined = Path::new(&cwd).join(paths::expanduser(&word));
  let Some(root) = joined.to_str().and_then(|path| hook_io::absolute_file_path(path, None)) else {
    return Err(format!("{tool} hook input does not name a searchable path"));
  };
  let resolved = paths::realpath(Path::new(&root));
  let physical = paths::realpath(&joined);
  let refused = wide.iter().any(|wide| {
    wide.written.starts_with(&root)
      || wide.resolved.starts_with(&resolved)
      || wide.resolved.starts_with(&physical)
  });
  Ok(refused.then(|| REASON.to_string()))
}

/// The working directory a lookup's relative paths resolve against: the event's `cwd`, else the hook's own
/// directory, kept absolute.
fn hook_cwd(tool: &str, event: &Value) -> Result<String, String> {
  let cwd = match hook_io::event_cwd(event)? {
    Some(cwd) => cwd,
    None => std::env::current_dir()
      .map(|dir| dir.to_string_lossy().into_owned())
      .map_err(|error| format!("the {tool} hook's working directory is unknown: {error}"))?,
  };
  let expanded = paths::expanduser(&cwd);
  if !expanded.starts_with('/') {
    return Err(format!("{tool} hook input cwd does not name an absolute path"));
  }
  Ok(expanded)
}

/// The `tool_input` object of a Grep or Glob event.
fn tool_input<'a>(tool: &str, event: &'a Value) -> Result<&'a Map<String, Value>, String> {
  event
    .get(event_types::TOOL_INPUT)
    .and_then(Value::as_object)
    .ok_or_else(|| format!("{tool} hook input must include an object tool_input"))
}

/// A string field of `tool_input`: absent and null read as `None`, another JSON type is malformed.
fn field<'a>(
  tool: &str,
  input: &'a Map<String, Value>,
  name: &str,
) -> Result<Option<&'a str>, String> {
  match input.get(name) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(text)) => Ok(Some(text.as_str())),
    Some(_) => Err(format!("{tool} hook input {name} must be a string")),
  }
}

/// The path a Grep or Glob call searches from: the base of an absolute Glob `pattern`, else its `path`, else
/// `cwd`. The tools trim whitespace around that directory, so the compare does too.
fn root_word(tool: &str, event: &Value, cwd: &str) -> Result<String, String> {
  let input = tool_input(tool, event)?;
  let pattern = field(tool, input, "pattern")?
    .ok_or_else(|| format!("{tool} hook input must include a string pattern"))?;
  let path = field(tool, input, "path")?;
  let word = if tool == event_types::GLOB_TOOL && pattern.starts_with('/') {
    pattern_base(pattern)
  } else {
    path.unwrap_or(cwd)
  };
  Ok(word.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}').to_string())
}

/// The directory Glob searches for an absolute pattern: the part before its first wildcard, cut back to the
/// last `/`. Without a wildcard that is the parent directory, which Glob searches for the last component.
fn pattern_base(pattern: &str) -> &str {
  let fixed = match pattern.find(['*', '?', '[', '{']) {
    Some(end) => &pattern[..end],
    None => pattern.trim_end_matches('/'),
  };
  match fixed.rfind('/') {
    Some(slash) if slash > 0 => &fixed[..slash],
    _ => "/",
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  /// A Grep or Glob hook event: `input` as `tool_input`, `cwd` when given.
  fn event(tool: &str, input: Value, cwd: Option<&str>) -> Value {
    let mut event = json!({"tool_name": tool, "tool_input": input});
    if let Some(cwd) = cwd {
      event["cwd"] = json!(cwd);
    }
    event
  }

  /// A Grep call on `path` from `cwd`, or without `path` when `None`.
  fn grep(path: Option<&str>, cwd: &str) -> Value {
    grep_filtered(path, cwd, None)
  }

  /// A Grep call on `path` from `cwd` with a `glob` file filter, as the recorded case had.
  fn grep_filtered(path: Option<&str>, cwd: &str, glob: Option<&str>) -> Value {
    let mut input = json!({"pattern": "needle"});
    if let Some(path) = path {
      input["path"] = json!(path);
    }
    if let Some(glob) = glob {
      input["glob"] = json!(glob);
    }
    event(event_types::GREP_TOOL, input, Some(cwd))
  }

  /// A Glob call on `pattern` from `cwd`.
  fn glob(pattern: &str, cwd: &str) -> Value {
    event(event_types::GLOB_TOOL, json!({"pattern": pattern}), Some(cwd))
  }

  /// The wide directories of a synthetic host: the store `/synthetic-home/.charliebot/sessions` and the
  /// workspace `/synthetic-workspace`.
  fn synthetic() -> Vec<Wide> {
    assemble(
      Some(Path::new("/synthetic-home/.charliebot")),
      Some(vec!["/synthetic-workspace".to_string()]),
      Path::new("/synthetic-home"),
    )
  }

  #[test]
  fn wide_roots_are_refused_and_bounded_roots_pass() {
    let wide = synthetic();
    for path in [
      "/synthetic-home/.charliebot/sessions",
      "/synthetic-home/.charliebot/sessions/",
      "/synthetic-home/.charliebot",
      "/synthetic-home",
      "/synthetic-workspace",
      "/",
      "/synthetic-home/../synthetic-home/.charliebot/sessions",
      "/synthetic-home/.charliebot/../.charliebot/sessions",
    ] {
      let call = grep(Some(path), "/tmp");
      assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some(), "{path}");
    }
    for path in [
      "/synthetic-home/.charliebot/sessions/00000000-0000-4000-8000-000000000001",
      "/synthetic-home/.charliebot/sessions/00000000-0000-4000-8000-000000000001/material",
      "/synthetic-home/.charliebot/memory",
      "/synthetic-workspace/charlie-bot",
      "/synthetic-workspace/charlie-bot/rust",
      "/tmp",
      "/etc",
    ] {
      let call = grep(Some(path), "/tmp");
      assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none(), "{path}");
    }
  }

  #[test]
  fn glob_root_is_the_fixed_leading_directory_of_an_absolute_pattern() {
    let wide = synthetic();
    let refused = [
      "/synthetic-home/.charliebot/sessions/**/*.md",
      "/synthetic-home/.charliebot/sessions/sess*/**",
      "/synthetic-home/.charliebot/*",
      "/synthetic-workspace/*/src",
    ];
    for pattern in refused {
      let call = glob(pattern, "/tmp");
      assert!(refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_some(), "{pattern}");
    }
    let passed = [
      "/synthetic-home/.charliebot/sessions/00000000-0000-4000-8000-000000000001/**/*.md",
      "/synthetic-workspace/charlie-bot/**/*.rs",
      "sessions/**/*.md",
      "**/*.rs",
    ];
    for (pattern, cwd) in
      passed.iter().map(|pattern| (*pattern, "/synthetic-workspace/charlie-bot"))
    {
      let call = glob(pattern, cwd);
      assert!(
        refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_none(),
        "{pattern} from {cwd}"
      );
    }
    // A relative pattern takes the hook's working directory: inside the store it is refused.
    let call = glob("sessions/**/*.md", "/synthetic-home/.charliebot");
    assert!(refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_some());
  }

  #[test]
  fn the_root_is_the_directory_the_tool_really_searches() {
    let wide = synthetic();
    let store = "/synthetic-home/.charliebot/sessions";
    let session = "/synthetic-home/.charliebot/sessions/s1";
    for (input, cwd) in [
      // An absolute pattern overrides `path`.
      (json!({"pattern": format!("{store}/**"), "path": "/tmp"}), "/tmp"),
      // Without a wildcard the parent directory is searched.
      (json!({"pattern": session}), "/tmp"),
      (json!({"pattern": "/synthetic-workspace/charlie-bot/"}), "/tmp"),
      // A `~` pattern is not expanded, so the working directory is searched.
      (json!({"pattern": "~/notes/*.md"}), "/synthetic-home"),
      // Whitespace around the searched directory is trimmed.
      (json!({"pattern": "**", "path": format!(" {store} ")}), "/tmp"),
      (json!({"pattern": format!("{store} /**")}), "/tmp"),
    ] {
      let call = event(event_types::GLOB_TOOL, input, Some(cwd));
      assert!(refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_some(), "{call}");
    }
    let call = grep(Some(&format!("\t{store}\n")), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some());
    // A bounded absolute pattern passes whatever `path` says.
    let input = json!({"pattern": format!("{session}/*.md"), "path": store});
    let call = event(event_types::GLOB_TOOL, input, Some("/tmp"));
    assert!(refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_none());
  }

  #[test]
  fn tilde_does_not_hide_a_wide_directory() {
    let home = process_home_dir();
    let workspace = home.join("workspace").to_string_lossy().into_owned();
    let wide = assemble(None, Some(vec![workspace]), &home);
    for path in ["~/workspace", "~/workspace/", "~/workspace/../workspace"] {
      let call = grep(Some(path), "/tmp");
      assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some(), "{path}");
    }
    let call = grep(Some("~/workspace/charlie-bot"), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none());
  }

  #[test]
  fn a_symbolic_link_to_the_store_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir(&store).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&store, &link).unwrap();
    let wide = vec![Wide::new(store.to_str().unwrap())];
    let call = grep(Some(link.to_str().unwrap()), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some());
    let session = link.join("s1");
    std::fs::create_dir(&session).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let alias = outside.join("alias");
    std::os::unix::fs::symlink(&session, &alias).unwrap();
    let parent = alias.join("..");
    let call = grep(parent.to_str(), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some());
    let call = glob(&format!("{}/**", parent.display()), "/tmp");
    assert!(refusal(event_types::GLOB_TOOL, &call, &wide).unwrap().is_some());
    let call = grep(Some(session.to_str().unwrap()), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none());
  }

  #[test]
  fn no_path_takes_the_hooks_working_directory() {
    let wide = synthetic();
    for (cwd, refused) in [
      ("/synthetic-home/.charliebot/sessions", true),
      ("/synthetic-home/.charliebot", true),
      ("/synthetic-home/.charliebot/sessions/s1", false),
      ("/synthetic-workspace/charlie-bot", false),
    ] {
      let call = grep(None, cwd);
      assert_eq!(
        refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some(),
        refused,
        "{cwd}"
      );
    }
  }

  #[test]
  fn malformed_tool_input_is_an_error() {
    let wide = synthetic();
    for input in [Value::Null, json!("text"), json!({"path": 3, "pattern": "x"}), json!({})] {
      let call = event(event_types::GREP_TOOL, input, Some("/tmp"));
      assert!(refusal(event_types::GREP_TOOL, &call, &wide).is_err());
    }
    let call = event(event_types::GLOB_TOOL, json!({"pattern": 3}), Some("/tmp"));
    assert!(refusal(event_types::GLOB_TOOL, &call, &wide).is_err());
    let call = json!({"tool_name": event_types::GREP_TOOL});
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).is_err());
  }

  #[test]
  fn an_unreadable_configuration_keeps_the_store_and_the_home_refused() {
    // `workspaces` `None` is the unreadable configuration: the store stays refused when known, and the home
    // directory and the directories above it join the refused set.
    let wide = assemble(Some(Path::new("/p")), None, Path::new("/home/user"));
    for root in ["/p/sessions", "/home/user", "/home", "/"] {
      let call = grep(Some(root), "/tmp");
      assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some(), "{root}");
    }
    // A directory below the home that the configuration cannot name passes.
    let call = grep(Some("/home/user/workspace"), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none());
    // With no profile home known either, only the home floor remains.
    let wide = assemble(None, None, Path::new("/home/user"));
    let call = grep(Some("/home/user"), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some());
    let call = grep(Some("/p/sessions"), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none());
    // A readable configuration can place both directories outside the home.
    let wide =
      assemble(Some(Path::new("/p")), Some(vec!["/w".to_string()]), Path::new("/home/user"));
    let call = grep(Some("/home/user"), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_some());
  }

  #[test]
  fn the_recorded_lookup_cases_hold() {
    let wide = wide_dirs();
    let store = sessions_dir_in(&charliebot_home_dir().expect("the test home resolves"));
    // The recorded 20 s Grep had the session store as `path` with a `glob` filter; it is refused now.
    let call = grep_filtered(Some(&store.to_string_lossy()), "/tmp", Some("**/*"));
    let reason = refusal(event_types::GREP_TOOL, &call, &wide).unwrap();
    assert!(
      reason.as_deref().is_some_and(|reason| {
        reason.contains("one session's directory") && reason.contains("charliebot session find")
      }),
      "{reason:?}"
    );
    // A Grep in one session's own subdirectory still passes.
    let session = store.join("00000000-0000-4000-8000-000000000001/material");
    let call = grep(Some(&session.to_string_lossy()), "/tmp");
    assert!(refusal(event_types::GREP_TOOL, &call, &wide).unwrap().is_none());
  }
}
