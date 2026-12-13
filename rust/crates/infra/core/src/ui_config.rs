//! The load-time check of the `ui:` section. The name a page uses for the user is optional; a blank one is refused,
//! since it would name no reader.

/// Refuse a `ui.user_name` that is blank, naming the section `key` in the error. An unset name exempts nothing, and the
/// checks read no name from it. The caller passes its section key, so this module imports nothing from `config`, which
/// calls it.
pub fn check_ui(key: &str, user_name: Option<&str>) -> Result<(), String> {
  if user_name.is_some_and(|name| name.trim().is_empty()) {
    return Err(format!("config.yaml: {key}.user_name is blank; remove the key or name the user"));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::check_ui;

  #[test]
  fn an_unset_or_named_user_passes_and_a_blank_name_is_refused() {
    assert!(check_ui("ui", None).is_ok());
    assert!(check_ui("ui", Some("Chao")).is_ok());
    assert!(check_ui("ui", Some("")).is_err());
    assert!(check_ui("ui", Some("  ")).is_err());
  }
}
