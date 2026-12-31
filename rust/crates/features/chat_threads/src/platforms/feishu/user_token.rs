//! The user-token verbs of `charliebot feishu`. `request` calls the Open API as the authorized user, and `consent-url`
//! prints the browser URL that starts a re-authorization. `exchange-code` stores the tokens a code returns. These read
//! and write the `feishu` credentials of the profile home, not the app's tenant token.

use std::path::{Path, PathBuf};

use charliebot_cli_common::credentials::{unavailable, unreadable};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::request::{self, Hosts, HttpClient, Request, RequestArgs, Response};
use charliebot_cli_common::urlencode::urlencode;
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::config;
use charliebot_core::credentials::{self, Credentials};
use charliebot_core::headers::CONTENT_TYPE;
use charliebot_core::home;
use charliebot_core::oauth::{
  ACCESS_TOKEN_FIELD, AUTHORIZATION_CODE_GRANT, GRANT_TYPE_FIELD, REDIRECT_URI_FIELD,
  REFRESH_TOKEN_FIELD, REFRESH_TOKEN_GRANT,
};
use charliebot_core::paths;
use reqwest::Method;
use serde_json::{Value, json};

use crate::platforms::feishu::client::BASE_URL;
use crate::platforms::feishu::package::NAME;

/// The browser endpoint that starts a re-authorization, relative to `BASE_URL` like every Open API path.
const AUTHORIZE_PATH: &str = "/open-apis/authen/v1/authorize";
/// The endpoint that mints the app token a user-token refresh carries.
const APP_TOKEN_PATH: &str = "/open-apis/auth/v3/app_access_token/internal";
/// The endpoint that trades a refresh token for a new user token.
const REFRESH_PATH: &str = "/open-apis/authen/v1/oidc/refresh_access_token";
/// The endpoint that trades an authorization code for a user token.
const EXCHANGE_PATH: &str = "/open-apis/authen/v1/oidc/access_token";
const REDIRECT_URI: &str = "http://localhost:9999/callback";
/// The open API's token-expired code.
const TOKEN_EXPIRED_CODE: i64 = 99991663;
/// The user-info endpoint reports the same expired token as an invalid access token.
const INVALID_ACCESS_TOKEN_CODE: i64 = 20005;

/// The hosts `request` sends the user token to.
pub const HOSTS: [&str; 2] = ["open.feishu.cn", "open.larksuite.com"];

/// The endpoints the command calls, and the hosts `request` may call. Tests point them at local stubs.
#[derive(Debug, Clone)]
pub(crate) struct Endpoints {
  authorize_url: String,
  app_token_url: String,
  refresh_url: String,
  exchange_url: String,
  hosts: Hosts,
}

impl Endpoints {
  pub(crate) fn production() -> Endpoints {
    Endpoints {
      authorize_url: format!("{BASE_URL}{AUTHORIZE_PATH}"),
      app_token_url: format!("{BASE_URL}{APP_TOKEN_PATH}"),
      refresh_url: format!("{BASE_URL}{REFRESH_PATH}"),
      exchange_url: format!("{BASE_URL}{EXCHANGE_PATH}"),
      hosts: Hosts::https(&HOSTS),
    }
  }
}

pub(crate) fn home_dir() -> Result<PathBuf, CliExit> {
  home::charliebot_home_dir().map_err(|_| unavailable(NAME, "user_access_token", None))
}

fn credentials_path(home: &Path) -> PathBuf {
  home.join(config::CREDENTIALS_FILENAME)
}

fn load(home: &Path) -> Result<Credentials, CliExit> {
  credentials::load_credentials(home)
    .map_err(|_| unavailable(NAME, "user_access_token", Some(&credentials_path(home))))
}

/// One required credential value. An empty value cannot authenticate, so it counts as unset.
fn required(credentials: &Credentials, key: &str, home: &Path) -> Result<String, CliExit> {
  let failure = || unavailable(NAME, key, Some(&credentials_path(home)));
  credentials.get(NAME, key).map_err(|error| unreadable(&error))?;
  credentials
    .require(NAME, key)
    .map_err(|_| failure())
    .and_then(|value| if value.trim().is_empty() { Err(failure()) } else { Ok(value) })
}

/// The send of one request with the stored token, refreshing and retrying once when it expired.
pub(crate) fn execute_request(
  home: &Path,
  args: &RequestArgs,
  endpoints: &Endpoints,
) -> Result<Vec<u8>, CliExit> {
  let request = args.prepare(endpoints.hosts)?;
  let credentials = load(home)?;
  let access = required(&credentials, "user_access_token", home)?;
  let client = HttpClient::new()?;
  let response = client.send(&request.clone().bearer(&access), &[access.as_str()])?;
  if token_expired(response.status, &response.body) {
    let refreshed = refresh(home, &credentials, endpoints, &client)?;
    let redactions = [refreshed.access.as_str(), refreshed.refresh.as_str(), access.as_str()];
    let retried = client.send(&request.bearer(&refreshed.access), &redactions)?;
    return finish(retried, &redactions);
  }
  finish(response, &[access.as_str()])
}

/// A 2xx body without an error code. Every other answer is an HTTP-style failure with exit 1.
fn finish(response: Response, redactions: &[&str]) -> Result<Vec<u8>, CliExit> {
  if !(200..300).contains(&response.status) {
    return Err(request::http_failure(response.status, &response.body, redactions));
  }
  if response_code(&response.body).is_some_and(|code| code != 0) {
    return Err(request::http_failure(response.status, &response.body, redactions));
  }
  Ok(request::redact_bytes(&response.body, redactions))
}

fn token_expired(status: u16, body: &[u8]) -> bool {
  status == 401
    || matches!(response_code(body), Some(TOKEN_EXPIRED_CODE) | Some(INVALID_ACCESS_TOKEN_CODE))
}

fn response_code(body: &[u8]) -> Option<i64> {
  serde_json::from_slice::<Value>(body).ok()?.get("code")?.as_i64()
}

struct Refreshed {
  access: String,
  refresh: String,
}

/// A refresh or an exchange writes both tokens, and the service spends the old one first. So a referenced entry is
/// refused before any request, while the file and the tokens it names are still good.
fn refuse_referenced_tokens(credentials: &Credentials) -> Result<(), CliExit> {
  for key in ["user_access_token", REFRESH_TOKEN_FIELD] {
    if credentials.is_reference(NAME, key) {
      return Err(CliExit::error(credentials::reference_write_refusal(NAME, key).to_string()));
    }
  }
  Ok(())
}

/// The skill's Token Refresh steps, inside this process: an app token mints a new user token, which
/// is written before the request retries.
fn refresh(
  home: &Path,
  credentials: &Credentials,
  endpoints: &Endpoints,
  client: &HttpClient,
) -> Result<Refreshed, CliExit> {
  refuse_referenced_tokens(credentials)?;
  let app_id = required(credentials, "app_id", home)?;
  let app_secret = required(credentials, "app_secret", home)?;
  let current_refresh = required(credentials, REFRESH_TOKEN_FIELD, home)?;
  let app_token =
    app_access_token(&app_id, &app_secret, endpoints, &[app_secret.as_str()], client)?;
  let redactions = [app_secret.as_str(), current_refresh.as_str(), app_token.as_str()];
  let body =
    json!({(GRANT_TYPE_FIELD): REFRESH_TOKEN_GRANT, (REFRESH_TOKEN_FIELD): current_refresh})
      .to_string();
  let request = Request::new(Method::POST, &endpoints.refresh_url)
    .header(CONTENT_TYPE, APPLICATION_JSON)
    .bearer(&app_token)
    .body(body.into_bytes());
  let payload = open_json(&request, "Feishu token refresh", &redactions, client)?;
  let access = data_string(&payload, ACCESS_TOKEN_FIELD, "Feishu token refresh")?;
  let refresh = data_string(&payload, REFRESH_TOKEN_FIELD, "Feishu token refresh")?;
  store_tokens(home, &access, &refresh)?;
  Ok(Refreshed { access, refresh })
}

fn app_access_token(
  app_id: &str,
  app_secret: &str,
  endpoints: &Endpoints,
  redactions: &[&str],
  client: &HttpClient,
) -> Result<String, CliExit> {
  let body = json!({"app_id": app_id, "app_secret": app_secret}).to_string();
  let request = Request::new(Method::POST, &endpoints.app_token_url)
    .header(CONTENT_TYPE, APPLICATION_JSON)
    .body(body.into_bytes());
  let payload = open_json(&request, "Feishu app token", redactions, client)?;
  string_field(&payload, "app_access_token", "Feishu app token")
}

/// One token endpoint's JSON answer. A non-2xx status or a nonzero `code` is an exit-1 failure.
fn open_json(
  request: &Request,
  operation: &str,
  redactions: &[&str],
  client: &HttpClient,
) -> Result<Value, CliExit> {
  let response = client.send(request, redactions)?;
  if !(200..300).contains(&response.status) {
    return Err(request::http_failure(response.status, &response.body, redactions));
  }
  let payload: Value = serde_json::from_slice(&response.body)
    .map_err(|_| CliExit::error(format!("{operation} returned invalid JSON")))?;
  if payload.get("code").and_then(Value::as_i64).is_some_and(|code| code != 0) {
    return Err(request::http_failure(response.status, &response.body, redactions));
  }
  Ok(payload)
}

fn string_field(payload: &Value, field: &str, operation: &str) -> Result<String, CliExit> {
  payload
    .get(field)
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
    .ok_or_else(|| CliExit::error(format!("{operation} did not return {field}")))
}

fn data_string(payload: &Value, field: &str, operation: &str) -> Result<String, CliExit> {
  let data = payload
    .get("data")
    .ok_or_else(|| CliExit::error(format!("{operation} did not return data")))?;
  string_field(data, field, operation)
}

/// The write of the new `user_access_token` and `refresh_token`, keeping every other byte of the file.
fn store_tokens(home: &Path, access: &str, refresh: &str) -> Result<(), CliExit> {
  let path = credentials_path(home);
  let original = std::fs::read(&path)
    .map_err(|_| CliExit::error(format!("could not read {}", paths::display(&path))))?;
  let text = String::from_utf8(original)
    .map_err(|_| CliExit::error(format!("{} must use UTF-8", paths::display(&path))))?;
  let updated = credentials::with_credential_values(
    &text,
    NAME,
    &[("user_access_token", access), (REFRESH_TOKEN_FIELD, refresh)],
  )
  .map_err(|error| CliExit::error(error.to_string()))?;
  credentials::write_credentials(home, updated.as_bytes())
    .map_err(|error| CliExit::error(error.to_string()))
}

pub(crate) fn consent_url(
  home: &Path,
  scopes: &[String],
  endpoints: &Endpoints,
) -> Result<String, CliExit> {
  let credentials = load(home)?;
  let app_id = required(&credentials, "app_id", home)?;
  let query = urlencode(&[
    ("app_id".to_string(), app_id),
    (REDIRECT_URI_FIELD.to_string(), REDIRECT_URI.to_string()),
    ("scope".to_string(), scopes.join(" ")),
  ]);
  Ok(format!("{}?{query}", endpoints.authorize_url))
}

pub(crate) fn exchange_code(home: &Path, code: &str, endpoints: &Endpoints) -> Result<(), CliExit> {
  let credentials = load(home)?;
  refuse_referenced_tokens(&credentials)?;
  let app_id = required(&credentials, "app_id", home)?;
  let app_secret = required(&credentials, "app_secret", home)?;
  let client = HttpClient::new()?;
  let app_token =
    app_access_token(&app_id, &app_secret, endpoints, &[app_secret.as_str()], &client)?;
  let redactions = [app_secret.as_str(), app_token.as_str(), code];
  let body = json!({(GRANT_TYPE_FIELD): AUTHORIZATION_CODE_GRANT, "code": code}).to_string();
  let request = Request::new(Method::POST, &endpoints.exchange_url)
    .header(CONTENT_TYPE, APPLICATION_JSON)
    .bearer(&app_token)
    .body(body.into_bytes());
  let payload = open_json(&request, "Feishu code exchange", &redactions, &client)?;
  let access = data_string(&payload, ACCESS_TOKEN_FIELD, "Feishu code exchange")?;
  let refresh = data_string(&payload, REFRESH_TOKEN_FIELD, "Feishu code exchange")?;
  store_tokens(home, &access, &refresh)
}

#[cfg(test)]
mod tests {
  use std::fs::Permissions;
  use std::os::unix::fs::PermissionsExt;

  use charliebot_cli_common::test_support::LoopbackServer;
  use tempfile::TempDir;

  use super::*;

  const ACCESS: &str = "synthetic-access-token";
  const REFRESH: &str = "synthetic-refresh-token";
  const NEW_ACCESS: &str = "synthetic-new-access-token";
  const NEW_REFRESH: &str = "synthetic-new-refresh-token";
  const APP_TOKEN: &str = "synthetic-app-token";
  const APP_SECRET: &str = "synthetic-app-secret";

  const TABLE: &str = concat!(
    "charliebot:\n  access_key: k\n",
    "feishu:\n  app_id: synthetic-app-id\n  app_secret: synthetic-app-secret\n",
    "  user_access_token: synthetic-access-token\n  refresh_token: synthetic-refresh-token\n",
    "linear:\n  api_key: l\n",
  );

  fn credentials_home(text: &str) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(config::CREDENTIALS_FILENAME);
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    home
  }

  fn request_args(url: &str) -> RequestArgs {
    RequestArgs {
      method: "GET".to_string(),
      url: url.to_string(),
      data_file: None,
      json: None,
      header: Vec::new(),
    }
  }

  /// The production endpoints with the request hosts of a test.
  fn loopback_hosts() -> Endpoints {
    Endpoints { hosts: Hosts::loopback(), ..Endpoints::production() }
  }

  fn error_text(error: &CliExit) -> String {
    serde_json::to_string(&error.body).unwrap()
  }

  fn assert_no_token(text: &str) {
    for token in [ACCESS, REFRESH, NEW_ACCESS, NEW_REFRESH, APP_TOKEN, APP_SECRET] {
      assert!(!text.contains(token), "an output contains a synthetic token");
    }
  }

  /// The shared loopback server, bound to this command's four endpoints.
  struct Stub(LoopbackServer);

  impl Stub {
    fn start(responses: Vec<(u16, Vec<u8>)>) -> Stub {
      Stub(LoopbackServer::start(responses))
    }

    fn base(&self) -> &str {
      self.0.base()
    }

    fn endpoints(&self) -> Endpoints {
      Endpoints {
        authorize_url: format!("{}/authorize", self.base()),
        app_token_url: format!("{}/app-token", self.base()),
        refresh_url: format!("{}/refresh", self.base()),
        exchange_url: format!("{}/exchange", self.base()),
        hosts: Hosts::loopback(),
      }
    }

    fn next(&self) -> String {
      self.0.next_request()
    }
  }

  fn json_response(value: Value) -> (u16, Vec<u8>) {
    (200, value.to_string().into_bytes())
  }

  #[test]
  fn request_uses_the_user_token_and_prints_the_body() {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![json_response(json!({"code": 0, "data": {"ok": true}}))]);

    let body = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap();
    let request = stub.next();
    let lowered = request.to_ascii_lowercase();

    assert_eq!(body, br#"{"code":0,"data":{"ok":true}}"#.to_vec());
    assert!(lowered.contains(&format!("authorization: bearer {ACCESS}")));
    assert!(request.starts_with("GET /api HTTP/1.1"));
    assert_no_token(&String::from_utf8_lossy(&body));
  }

  #[test]
  fn a_feishu_error_code_exits_one_and_redacts_the_token() {
    let home = credentials_home(TABLE);
    let stub =
      Stub::start(vec![json_response(json!({"code": 10003, "msg": format!("denied {ACCESS}")}))]);

    let error = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap_err();
    let _ = stub.next();
    let text = error_text(&error);

    assert_eq!(error.code, 1);
    assert_eq!(error.body["status"], 200);
    assert!(error.body["response"].as_str().unwrap().contains("[redacted]"));
    assert_no_token(&text);
  }

  #[test]
  fn a_non_2xx_status_exits_one() {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![(403, br#"{"msg":"denied"}"#.to_vec())]);

    let error = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap_err();
    let _ = stub.next();

    assert_eq!(error.code, 1);
    assert_eq!(error.body["status"], 403);
    assert_no_token(&error_text(&error));
  }

  #[test]
  fn a_missing_token_is_a_credential_failure() {
    let home = credentials_home("feishu:\n  app_id: a\n  app_secret: synthetic-app-secret\n");

    let error =
      execute_request(home.path(), &request_args("http://127.0.0.1:1/api"), &loopback_hosts())
        .unwrap_err();

    assert_eq!(error.code, 3);
    assert_no_token(&error_text(&error));
  }

  #[test]
  fn a_command_whose_token_cannot_be_read_names_the_entry_and_sends_nothing() {
    let home = credentials_home(&TABLE.replace(ACCESS, "op://Vault/Feishu/access"));
    let stub = Stub::start(vec![]);

    let error = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap_err();

    assert_eq!(
      error.body["error"],
      "credentials.feishu.user_access_token: op://Vault/Feishu/access needs the CharlieBot server, which is not running"
    );
    assert!(stub.0.no_request());
  }

  fn refreshes_writes_both_tokens_and_retries(code: i64) {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![
      json_response(json!({"code": code})),
      json_response(json!({"code": 0, "app_access_token": APP_TOKEN})),
      json_response(
        json!({"code": 0, "data": {"access_token": NEW_ACCESS, "refresh_token": NEW_REFRESH}}),
      ),
      json_response(json!({"code": 0, "data": {"ok": true}})),
    ]);

    let body = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap();
    let first = stub.next();
    let app_request = stub.next();
    let refresh_request = stub.next();
    let retried = stub.next();

    assert!(first.to_ascii_lowercase().contains(&format!("authorization: bearer {ACCESS}")));
    assert!(app_request.starts_with("POST /app-token HTTP/1.1"));
    assert!(
      app_request.ends_with(r#"{"app_id":"synthetic-app-id","app_secret":"synthetic-app-secret"}"#)
    );
    assert!(
      refresh_request.to_ascii_lowercase().contains(&format!("authorization: bearer {APP_TOKEN}"))
    );
    assert!(
      refresh_request
        .ends_with(&format!(r#"{{"grant_type":"refresh_token","refresh_token":"{REFRESH}"}}"#))
    );
    assert!(retried.to_ascii_lowercase().contains(&format!("authorization: bearer {NEW_ACCESS}")));
    assert_eq!(body, br#"{"code":0,"data":{"ok":true}}"#.to_vec());

    let saved = std::fs::read_to_string(home.path().join(config::CREDENTIALS_FILENAME)).unwrap();
    assert_eq!(saved, TABLE.replace(ACCESS, NEW_ACCESS).replace(REFRESH, NEW_REFRESH));
    assert_eq!(
      std::fs::metadata(home.path().join(config::CREDENTIALS_FILENAME))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777,
      0o600
    );
    assert_no_token(&String::from_utf8_lossy(&body));
  }

  #[test]
  fn an_expired_token_refreshes_writes_both_tokens_and_retries() {
    refreshes_writes_both_tokens_and_retries(TOKEN_EXPIRED_CODE);
  }

  #[test]
  fn an_invalid_access_token_refreshes_writes_both_tokens_and_retries() {
    refreshes_writes_both_tokens_and_retries(INVALID_ACCESS_TOKEN_CODE);
  }

  #[test]
  fn a_401_also_refreshes_and_retries_once() {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![
      (401, br#"{"msg":"expired"}"#.to_vec()),
      json_response(json!({"code": 0, "app_access_token": APP_TOKEN})),
      json_response(
        json!({"code": 0, "data": {"access_token": NEW_ACCESS, "refresh_token": NEW_REFRESH}}),
      ),
      json_response(json!({"code": 0})),
    ]);

    execute_request(home.path(), &request_args(&format!("{}/api", stub.base())), &stub.endpoints())
      .unwrap();
    for _ in 0..4 {
      let _ = stub.next();
    }

    let saved = std::fs::read_to_string(home.path().join(config::CREDENTIALS_FILENAME)).unwrap();
    assert!(saved.contains(&format!("user_access_token: {NEW_ACCESS}")));
  }

  #[test]
  fn a_failed_refresh_exits_one_and_keeps_the_file_unchanged() {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![
      (401, br#"{"msg":"expired"}"#.to_vec()),
      json_response(json!({"code": 0, "app_access_token": APP_TOKEN})),
      (400, json!({"msg": format!("bad {REFRESH}")}).to_string().into_bytes()),
    ]);

    let error = execute_request(
      home.path(),
      &request_args(&format!("{}/api", stub.base())),
      &stub.endpoints(),
    )
    .unwrap_err();
    for _ in 0..3 {
      let _ = stub.next();
    }

    assert_eq!(error.code, 1);
    assert_no_token(&error_text(&error));
    assert_eq!(
      std::fs::read_to_string(home.path().join(config::CREDENTIALS_FILENAME)).unwrap(),
      TABLE
    );
  }

  #[test]
  fn a_referenced_token_is_refused_before_any_request_that_would_replace_it() {
    let table = TABLE.replace(REFRESH, "op://Vault/Feishu/refresh");
    let home = credentials_home(&table);
    // Only the API call that finds the token expired goes out; no refresh or exchange request follows it.
    let stub = Stub::start(vec![(401, br#"{"msg":"expired"}"#.to_vec())]);
    let url = format!("{}/api", stub.base());

    let refreshed =
      execute_request(home.path(), &request_args(&url), &stub.endpoints()).unwrap_err();
    let _ = stub.next();
    let exchanged = exchange_code(home.path(), "synthetic-code", &stub.endpoints()).unwrap_err();

    for error in [refreshed, exchanged] {
      assert!(error_text(&error).contains("credentials.feishu.refresh_token"), "{:?}", error.body);
    }
    assert!(stub.0.no_request());
    let saved = std::fs::read_to_string(home.path().join(config::CREDENTIALS_FILENAME)).unwrap();
    assert_eq!(saved, table);
  }

  #[test]
  fn consent_url_names_the_app_and_scopes_without_a_token() {
    let home = credentials_home(TABLE);
    let url = consent_url(
      home.path(),
      &["docs:permission.setting:read".to_string(), "search:docs:read".to_string()],
      &Endpoints::production(),
    )
    .unwrap();

    assert!(url.starts_with(&format!("{BASE_URL}{AUTHORIZE_PATH}?app_id=synthetic-app-id")));
    assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A9999%2Fcallback"));
    assert!(url.contains("scope=docs%3Apermission.setting%3Aread+search%3Adocs%3Aread"));
    assert_no_token(&url);
  }

  #[test]
  fn exchange_code_stores_the_new_tokens() {
    let home = credentials_home(TABLE);
    let stub = Stub::start(vec![
      json_response(json!({"code": 0, "app_access_token": APP_TOKEN})),
      json_response(
        json!({"code": 0, "data": {"access_token": NEW_ACCESS, "refresh_token": NEW_REFRESH}}),
      ),
    ]);

    exchange_code(home.path(), "synthetic-code", &stub.endpoints()).unwrap();
    let app_request = stub.next();
    let exchange_request = stub.next();

    assert!(app_request.starts_with("POST /app-token HTTP/1.1"));
    assert!(
      exchange_request.ends_with(r#"{"grant_type":"authorization_code","code":"synthetic-code"}"#)
    );
    let saved = std::fs::read_to_string(home.path().join(config::CREDENTIALS_FILENAME)).unwrap();
    assert_eq!(saved, TABLE.replace(ACCESS, NEW_ACCESS).replace(REFRESH, NEW_REFRESH));
  }

  #[test]
  fn usage_errors_exit_two_without_a_token() {
    let home = credentials_home(TABLE);
    let error =
      execute_request(home.path(), &request_args("relative/path"), &Endpoints::production())
        .unwrap_err();
    assert_eq!(error.code, 2);
    assert_no_token(&error_text(&error));
  }

  #[test]
  fn a_url_outside_the_hosts_is_refused_before_the_credentials_file_is_read() {
    let home = tempfile::tempdir().unwrap();
    for url in [
      "https://evil.example/x",
      "http://open.feishu.cn/x",
      "https://open.feishu.cn:443/x",
      "https://open.feishu.cn.evil.example/x",
      "https://evilopen.feishu.cn/x",
      "https://open.feishu.cn@evil.example/",
    ] {
      let error =
        execute_request(home.path(), &request_args(url), &Endpoints::production()).unwrap_err();
      assert_eq!(error.code, 2, "{url}");
      assert!(error_text(&error).contains("only to an https URL"), "{url}");
    }
  }

  #[test]
  fn the_open_api_urls_are_admitted() {
    for url in [
      "https://open.feishu.cn/open-apis/authen/v1/user_info",
      "https://open.larksuite.com/open-apis/authen/v1/user_info",
    ] {
      assert!(request_args(url).prepare(Endpoints::production().hosts).is_ok(), "{url}");
    }
  }
}
