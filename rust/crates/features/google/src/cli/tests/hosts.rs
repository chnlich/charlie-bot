//! The hosts `google request` sends an access token to.

use super::*;

#[test]
fn a_url_outside_the_hosts_is_refused_before_the_credentials_file_is_read() {
  let home = tempfile::tempdir().unwrap();
  for url in [
    "https://evil.example/x",
    "http://gmail.googleapis.com/x",
    "https://gmail.googleapis.com:443/x",
    "https://gmail.googleapis.com.evil.example/x",
    "https://evilgmail.googleapis.com/x",
    "https://gmail.googleapis.com@evil.example/",
    "https://storage.googleapis.com/bucket/x",
  ] {
    let error =
      execute_request(&credentials_path(&home), None, &request_args(url), &Endpoints::production())
        .unwrap_err();
    assert_eq!(error.code, 2, "{url}");
    assert!(error_text(&error).contains("only to an https URL"), "{url}");
  }
}

#[test]
fn the_urls_of_real_use_are_admitted() {
  let hosts = Endpoints::production().hosts;
  for url in [
    "https://gmail.googleapis.com/gmail/v1/users/me/messages",
    "https://docs.googleapis.com/v1/documents/abc",
    "https://www.googleapis.com/calendar/v3/calendars/primary/events",
    "https://www.googleapis.com/drive/v3/files",
  ] {
    assert!(request_args(url).prepare(hosts).is_ok(), "{url}");
  }
  let home = tempfile::tempdir().unwrap();
  let body = home.path().join("body");
  std::fs::write(&body, "x").unwrap();
  let mut upload =
    request_args("https://www.googleapis.com/upload/drive/v3/files/abc?uploadType=media");
  upload.method = "PATCH".to_string();
  upload.data_file = Some(body);
  assert!(upload.prepare(hosts).is_ok());
}
