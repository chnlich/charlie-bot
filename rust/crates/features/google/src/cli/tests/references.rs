//! A referenced account entry is never sent or written over.

use super::*;

#[test]
fn a_referenced_token_is_never_sent_or_written_over() {
  let text = DEFAULT_TABLE.replace("default-refresh", "op://Vault/Google/refresh");
  let home = credentials_home(&text);
  let table = table(&home);
  let stub = Stub::start(vec![]);
  let reference = "credentials.google.refresh_token";

  let minted = execute_request(
    &credentials_path(&home),
    None,
    &request_args(&format!("{}/api", stub.base())),
    &stub.endpoints(),
  )
  .unwrap_err();
  assert!(error_text(&minted).contains(reference), "{}", error_text(&minted));
  assert!(error_text(&minted).contains("needs the CharlieBot server"));

  let added = add_account(
    &table,
    "default",
    "a@example.com",
    "http://localhost/?state=default&code=synthetic",
    None,
    None,
    &stub.endpoints(),
  )
  .unwrap_err();
  assert!(error_text(&added).contains(reference), "{}", error_text(&added));

  assert!(stub.no_request());
  assert_eq!(std::fs::read_to_string(credentials_path(&home)).unwrap(), text);
}
