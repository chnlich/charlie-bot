//! The load-time check of the `ui:` section. The name a page uses for the user is optional; a blank one is refused,
//! since it would name no reader. Each entry of the known-terms list is a term the reader knows, so a blank entry is
//! refused for the same reason.

/// Refuse a `ui.user_name` that is blank, and a `ui.known_terms` entry that is blank, naming the section `key` in the
/// error. An unset name exempts nothing, and the checks read no name from it. The caller passes its section key, so this
/// module imports nothing from `config`, which calls it.
pub fn check_ui(key: &str, user_name: Option<&str>, known_terms: &[String]) -> Result<(), String> {
  if user_name.is_some_and(|name| name.trim().is_empty()) {
    return Err(format!("config.yaml: {key}.user_name is blank; remove the key or name the user"));
  }
  if known_terms.iter().any(|term| term.trim().is_empty()) {
    return Err(format!(
      "config.yaml: {key}.known_terms holds a blank entry; remove it or name the term"
    ));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::check_ui;

  #[test]
  fn an_unset_or_named_user_passes_and_a_blank_name_is_refused() {
    assert!(check_ui("ui", None, &[]).is_ok());
    assert!(check_ui("ui", Some("Morgan"), &[]).is_ok());
    assert!(check_ui("ui", Some(""), &[]).is_err());
    assert!(check_ui("ui", Some("  "), &[]).is_err());
  }

  #[test]
  fn named_known_terms_pass_and_a_blank_entry_is_refused() {
    let terms = ["Harbor".to_string(), "take off".to_string()];
    assert!(check_ui("ui", None, &terms).is_ok());
    assert!(check_ui("ui", None, &["Harbor".to_string(), " ".to_string()]).is_err());
  }
}
