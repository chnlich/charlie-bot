use std::collections::HashSet;
use std::path::{Component, Path};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::linear_config::LinearWriteLanguage;
use charliebot_core::{config, home};
use charliebot_store::{layout, metadata};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LinearLanguage {
  En,
  Zh,
}

/// Where a request's Linear language comes from. A refusal names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LanguageSource {
  /// The host config's `linear.write_language`.
  Host,
  /// The nearest subtree prompt's `Linear-Language` directive.
  Subtree,
}

/// The Linear language of a request and its source: the nearest subtree `Linear-Language` directive, else the host's
/// `linear.write_language`. `None` applies no language check.
pub(super) fn resolve_linear_language(
  home: &Path,
  session_id: Option<&str>,
  host_language: Option<LinearWriteLanguage>,
) -> Result<Option<(LinearLanguage, LanguageSource)>, CliExit> {
  let host = host_language.map(|language| match language {
    LinearWriteLanguage::En => (LinearLanguage::En, LanguageSource::Host),
  });
  let Some(session_id) = session_id.map(str::trim).filter(|session_id| !session_id.is_empty())
  else {
    return Ok(host);
  };
  validate_path_component(session_id, "session id")?;

  let mut current_session_id = Some(session_id.to_string());
  let mut visited = HashSet::new();
  let mut prompt_refs = Vec::new();
  while let Some(session_id) = current_session_id {
    validate_path_component(&session_id, "session id")?;
    if !visited.insert(session_id.clone()) {
      return Err(CliExit::error(format!("task parent cycle detected at session {session_id:?}")));
    }

    let session_dir = config::sessions_dir_in(home).join(&session_id);
    let metadata_path = layout::metadata_path(&session_dir);
    let metadata = metadata::read_session_metadata(&metadata_path)
      .map_err(|error| {
        CliExit::error(format!("could not read {}: {error}", metadata_path.display()))
      })?
      .ok_or_else(|| {
        CliExit::error(format!(
          "could not read {}: metadata is missing or empty",
          metadata_path.display()
        ))
      })?;

    if let Some(prompt_ref) =
      metadata.subtree_prompt_ref.filter(|prompt_ref| !prompt_ref.is_empty())
    {
      validate_path_component(&prompt_ref, "subtree prompt reference")?;
      prompt_refs.push(prompt_ref);
    }

    current_session_id = metadata.task_parent_id;
    if let Some(parent_id) = current_session_id.as_deref() {
      validate_path_component(parent_id, "task parent id")?;
    }
  }

  // Prompts apply from the root down, so the nearest declaration overwrites each farther one and the host setting.
  let mut resolved = host;
  for prompt_ref in prompt_refs.into_iter().rev() {
    let prompt_path =
      home.join(home::PROMPT_BODIES_DIR_NAME).join(home::prompt_body_file_name(&prompt_ref));
    let prompt_body = std::fs::read_to_string(&prompt_path).map_err(|error| {
      CliExit::error(format!("could not read {}: {error}", prompt_path.display()))
    })?;
    if let Some(declared) = parse_linear_language_directive(&prompt_body, &prompt_path)? {
      resolved = Some((declared, LanguageSource::Subtree));
    }
  }
  Ok(resolved)
}

fn validate_path_component(value: &str, label: &str) -> Result<(), CliExit> {
  let components: Vec<_> = Path::new(value).components().collect();
  if value.is_empty()
    || value.contains("..")
    || value.contains('/')
    || value.contains('\\')
    || !matches!(components.as_slice(), [Component::Normal(_)])
  {
    return Err(CliExit::error(format!(
      "invalid {label} {value:?}: path traversal is not allowed"
    )));
  }
  Ok(())
}

fn parse_linear_language_directive(
  text: &str,
  prompt_path: &Path,
) -> Result<Option<LinearLanguage>, CliExit> {
  let mut language = None;
  for line in text.lines() {
    let Some((name, value)) = line.trim().split_once(':') else {
      continue;
    };
    if !name.eq_ignore_ascii_case("linear-language") {
      continue;
    }

    let value = value.trim();
    let declared = if value.eq_ignore_ascii_case("en") {
      LinearLanguage::En
    } else if value.eq_ignore_ascii_case("zh") {
      LinearLanguage::Zh
    } else {
      return Err(CliExit::error(format!(
        "invalid Linear-Language value {value:?} in {}",
        prompt_path.display()
      )));
    };

    if language.is_some_and(|existing| existing != declared) {
      return Err(CliExit::error(format!(
        "conflicting Linear-Language declarations in {}",
        prompt_path.display()
      )));
    }
    language = Some(declared);
  }
  Ok(language)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  const EN_HOST: Option<LinearWriteLanguage> = Some(LinearWriteLanguage::En);
  const HOST_EN: Option<(LinearLanguage, LanguageSource)> =
    Some((LinearLanguage::En, LanguageSource::Host));

  fn write_metadata(
    home: &Path,
    session_id: &str,
    parent_id: Option<&str>,
    prompt_ref: Option<&str>,
  ) {
    let session_dir = config::sessions_dir_in(home).join(session_id);
    std::fs::create_dir_all(&session_dir).unwrap();
    let value = json!({
      "id": session_id,
      "name": session_id,
      "schema_version": 2,
      "profile": "worker",
      "task_parent_id": parent_id,
      "subtree_prompt_ref": prompt_ref
    });
    std::fs::write(layout::metadata_path(&session_dir), value.to_string()).unwrap();
  }

  fn write_prompt(home: &Path, prompt_ref: &str, text: &str) {
    let directory = home.join(home::PROMPT_BODIES_DIR_NAME);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(format!("{prompt_ref}.md")), text).unwrap();
  }

  fn assert_error(
    result: Result<Option<(LinearLanguage, LanguageSource)>, CliExit>,
    expected: &str,
  ) {
    let error = result.unwrap_err();
    assert_eq!(error.code, 1);
    assert!(serde_json::to_string(&error.body).unwrap().contains(expected));
  }

  #[test]
  fn missing_or_blank_session_id_applies_only_the_host_setting() {
    let home = Path::new("missing-home");
    assert_eq!(resolve_linear_language(home, None, None).unwrap(), None);
    assert_eq!(resolve_linear_language(home, Some(" \t "), None).unwrap(), None);
    assert_eq!(resolve_linear_language(home, None, EN_HOST).unwrap(), HOST_EN);
  }

  #[test]
  fn nearest_declared_ancestor_language_wins() {
    let zh_root_home = tempfile::tempdir().unwrap();
    write_metadata(zh_root_home.path(), "root", None, Some("root-rule"));
    write_metadata(zh_root_home.path(), "middle", Some("root"), None);
    write_metadata(zh_root_home.path(), "leaf", Some("middle"), None);
    write_prompt(zh_root_home.path(), "root-rule", "Linear-Language: zh\n");
    assert_eq!(
      resolve_linear_language(zh_root_home.path(), Some("leaf"), None).unwrap(),
      Some((LinearLanguage::Zh, LanguageSource::Subtree))
    );

    let en_override_home = tempfile::tempdir().unwrap();
    write_metadata(en_override_home.path(), "root", None, Some("root-rule"));
    write_metadata(en_override_home.path(), "leaf", Some("root"), Some("leaf-rule"));
    write_prompt(en_override_home.path(), "root-rule", "Linear-Language: zh\n");
    write_prompt(en_override_home.path(), "leaf-rule", "Linear-Language: en\n");
    assert_eq!(
      resolve_linear_language(en_override_home.path(), Some("leaf"), None).unwrap(),
      Some((LinearLanguage::En, LanguageSource::Subtree))
    );

    let zh_override_home = tempfile::tempdir().unwrap();
    write_metadata(zh_override_home.path(), "root", None, Some("root-rule"));
    write_metadata(zh_override_home.path(), "leaf", Some("root"), Some("leaf-rule"));
    write_prompt(zh_override_home.path(), "root-rule", "Linear-Language: en\n");
    write_prompt(zh_override_home.path(), "leaf-rule", "Linear-Language: zh\n");
    assert_eq!(
      resolve_linear_language(zh_override_home.path(), Some("leaf"), None).unwrap(),
      Some((LinearLanguage::Zh, LanguageSource::Subtree))
    );
  }

  #[test]
  fn subtree_declaration_overrides_the_host_setting_and_its_absence_keeps_it() {
    let home = tempfile::tempdir().unwrap();
    write_metadata(home.path(), "root", None, Some("root-rule"));
    write_metadata(home.path(), "leaf", Some("root"), None);
    write_prompt(home.path(), "root-rule", "Linear-Language: zh\n");
    assert_eq!(
      resolve_linear_language(home.path(), Some("leaf"), EN_HOST).unwrap(),
      Some((LinearLanguage::Zh, LanguageSource::Subtree))
    );

    let undeclared = tempfile::tempdir().unwrap();
    write_metadata(undeclared.path(), "root", None, None);
    write_metadata(undeclared.path(), "leaf", Some("root"), None);
    assert_eq!(resolve_linear_language(undeclared.path(), Some("leaf"), EN_HOST).unwrap(), HOST_EN);
  }

  #[test]
  fn declarations_are_case_insensitive_and_allow_surrounding_whitespace() {
    let home = tempfile::tempdir().unwrap();
    write_metadata(home.path(), "leaf", None, Some("rule"));
    write_prompt(home.path(), "rule", "  linear-language:   ZH  \n");
    assert_eq!(
      resolve_linear_language(home.path(), Some("leaf"), None).unwrap(),
      Some((LinearLanguage::Zh, LanguageSource::Subtree))
    );
  }

  #[test]
  fn absent_declarations_resolve_to_the_host_setting_or_to_no_check() {
    let home = tempfile::tempdir().unwrap();
    write_metadata(home.path(), "root", None, None);
    write_metadata(home.path(), "leaf", Some("root"), None);
    assert_eq!(resolve_linear_language(home.path(), Some("leaf"), None).unwrap(), None);
    assert_eq!(resolve_linear_language(home.path(), Some("leaf"), EN_HOST).unwrap(), HOST_EN);
  }

  #[test]
  fn invalid_and_conflicting_declarations_fail_even_when_a_child_overrides_them() {
    for declaration in ["Linear-Language: fr", "Linear-Language:"] {
      let home = tempfile::tempdir().unwrap();
      write_metadata(home.path(), "leaf", None, Some("rule"));
      write_prompt(home.path(), "rule", declaration);
      let error = resolve_linear_language(home.path(), Some("leaf"), None).unwrap_err();
      let message = serde_json::to_string(&error.body).unwrap();
      assert_eq!(error.code, 1);
      assert!(message.contains("invalid Linear-Language value"));
      assert!(message.contains("rule.md"));
    }

    let conflict_home = tempfile::tempdir().unwrap();
    write_metadata(conflict_home.path(), "leaf", None, Some("rule"));
    write_prompt(conflict_home.path(), "rule", "Linear-Language: zh\nLinear-Language: en\n");
    assert_error(
      resolve_linear_language(conflict_home.path(), Some("leaf"), None),
      "conflicting Linear-Language",
    );

    let ancestor_home = tempfile::tempdir().unwrap();
    write_metadata(ancestor_home.path(), "root", None, Some("root-rule"));
    write_metadata(ancestor_home.path(), "leaf", Some("root"), Some("leaf-rule"));
    write_prompt(ancestor_home.path(), "root-rule", "Linear-Language: fr\n");
    write_prompt(ancestor_home.path(), "leaf-rule", "Linear-Language: zh\n");
    assert_error(resolve_linear_language(ancestor_home.path(), Some("leaf"), None), "fr");
  }

  #[test]
  fn missing_or_invalid_metadata_and_missing_prompt_bodies_fail_fast() {
    let missing_home = tempfile::tempdir().unwrap();
    assert_error(resolve_linear_language(missing_home.path(), Some("missing"), None), "metadata");

    let missing_ancestor_home = tempfile::tempdir().unwrap();
    write_metadata(missing_ancestor_home.path(), "leaf", Some("missing-root"), None);
    assert_error(
      resolve_linear_language(missing_ancestor_home.path(), Some("leaf"), None),
      "metadata",
    );

    let corrupt_home = tempfile::tempdir().unwrap();
    let session_dir = config::sessions_dir_in(corrupt_home.path()).join("broken");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(layout::metadata_path(&session_dir), "{").unwrap();
    assert_error(
      resolve_linear_language(corrupt_home.path(), Some("broken"), None),
      "invalid session metadata",
    );

    let body_home = tempfile::tempdir().unwrap();
    write_metadata(body_home.path(), "leaf", None, Some("missing-rule"));
    assert_error(resolve_linear_language(body_home.path(), Some("leaf"), None), "missing-rule.md");

    let unreadable_metadata_home = tempfile::tempdir().unwrap();
    let session_dir = config::sessions_dir_in(unreadable_metadata_home.path()).join("unreadable");
    std::fs::create_dir_all(layout::metadata_path(&session_dir)).unwrap();
    assert_error(
      resolve_linear_language(unreadable_metadata_home.path(), Some("unreadable"), None),
      "could not read",
    );

    let unreadable_body_home = tempfile::tempdir().unwrap();
    write_metadata(unreadable_body_home.path(), "leaf", None, Some("unreadable-rule"));
    std::fs::create_dir_all(
      unreadable_body_home.path().join(home::PROMPT_BODIES_DIR_NAME).join("unreadable-rule.md"),
    )
    .unwrap();
    assert_error(
      resolve_linear_language(unreadable_body_home.path(), Some("leaf"), None),
      "unreadable-rule.md",
    );
  }

  #[test]
  fn cycles_and_path_traversal_fail_fast() {
    let cycle_home = tempfile::tempdir().unwrap();
    write_metadata(cycle_home.path(), "first", Some("second"), None);
    write_metadata(cycle_home.path(), "second", Some("first"), None);
    assert_error(resolve_linear_language(cycle_home.path(), Some("first"), None), "cycle");

    let input_home = tempfile::tempdir().unwrap();
    for unsafe_id in ["../outside", "a/b", r"a\b", ".."] {
      assert_error(
        resolve_linear_language(input_home.path(), Some(unsafe_id), None),
        "path traversal",
      );
    }

    let parent_home = tempfile::tempdir().unwrap();
    write_metadata(parent_home.path(), "leaf", Some("../outside"), None);
    assert_error(resolve_linear_language(parent_home.path(), Some("leaf"), None), "path traversal");

    let prompt_home = tempfile::tempdir().unwrap();
    write_metadata(prompt_home.path(), "leaf", None, Some("../outside"));
    assert_error(resolve_linear_language(prompt_home.path(), Some("leaf"), None), "path traversal");
  }
}
