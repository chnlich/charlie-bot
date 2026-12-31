use tempfile::TempDir;

use super::super::SecretMask;
use crate::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};

const SECRETS: [&str; 9] = [
  "synthetic-json-access-0123456789",
  "synthetic\\/json\\/escaped-0123456789",
  "synthetic-env-token-0123456789",
  "synthetic-netrc-pass-0123456789",
  "c3ludGhldGljLXBlbS1ib2R5LWxpbmUtb25l",
  "c3ludGhldGljLXNzaC1ib2R5LWxpbmUtb25l",
  "c3ludGhldGljLWluLWpzb24tYm9keS1saW5l",
  "synthetic-one-line-0123456789",
  "c3ludGhldGljLXBhZGRlZC10b2tlbg==",
];

const PLAIN: [&str; 6] = [
  "synthetic-alias-of-the-account",
  "https://synthetic.example/api/v1/path",
  "2026-01-01T00:00:00Z-synthetic",
  "synthetic.example.machine.name",
  "synthetic-login-name@example",
  "-----BEGIN OPENSSH PRIVATE KEY-----",
];

fn files() -> Vec<(&'static str, String)> {
  let [json, escaped, env, netrc, pem, ssh, in_json, line, padded] = SECRETS;
  let [alias, url, date, machine, login, begin] = PLAIN;
  let pem_text = format!("-----BEGIN PRIVATE KEY-----\n{pem}\nYWI=\n-----END PRIVATE KEY-----\n");
  let json_text = format!(
    "{{\"alias\": \"{alias}\", \"url\": \"{url}\", \"oauth\": [{{\"accessToken\": \"{json}\", \
     \"createdAt\": \"{date}\"}}], \"client_secret\": \"{escaped}\", \"private_key\": \
     \"-----BEGIN PRIVATE KEY-----\\n{in_json}\\n-----END PRIVATE KEY-----\\n\"}}"
  );
  vec![
    ("account.json", json_text),
    ("app.env", format!("# comment\nexport SERVICE_TOKEN=\"{env}\"\nSERVICE_URL={url}\n")),
    ("netrc", format!("machine {machine}\n  login {login}\n  password {netrc}\n")),
    ("key.pem", pem_text),
    ("id_ed25519", format!("{begin}\n{ssh}\n-----END OPENSSH PRIVATE KEY-----\n")),
    ("token", format!("  {line}\n")),
    ("padded", format!("{padded}\n")),
  ]
}

fn home_listing(names: &[&str]) -> TempDir {
  let home = tempfile::tempdir().unwrap();
  for (name, text) in files() {
    std::fs::write(home.path().join(name), text).unwrap();
  }
  let list: String =
    names.iter().map(|name| format!("    - {}\n", home.path().join(name).display())).collect();
  std::fs::write(home.path().join(CONFIG_FILENAME), format!("paths:\n  secret_files:\n{list}"))
    .unwrap();
  home
}

#[test]
fn each_form_masks_its_secrets_and_leaves_the_other_text() {
  let names: Vec<&str> = files().iter().map(|(name, _)| *name).collect();
  let home = home_listing(&names);
  let mask = SecretMask::load(home.path()).unwrap();
  let shown: String = files().iter().map(|(_, text)| mask.mask_str(text).unwrap()).collect();
  for secret in SECRETS {
    assert!(!shown.contains(secret), "{secret} is shown");
  }
  for plain in PLAIN {
    assert!(shown.contains(plain), "{plain} is masked");
  }
}

#[test]
fn a_bad_file_is_named_without_its_content_and_the_others_stay_masked() {
  let home = home_listing(&["app.env", "missing", "unknown"]);
  std::fs::write(home.path().join("unknown"), "synthetic-first-line\nsynthetic second\n").unwrap();
  std::fs::write(home.path().join(CREDENTIALS_FILENAME), "s: [synthetic-broken\n").unwrap();
  let (mask, fault) = SecretMask::load_partial(home.path());
  let fault = fault.unwrap().to_string();
  for name in ["missing", "unknown", CREDENTIALS_FILENAME] {
    assert!(fault.contains(name), "{fault}");
  }
  assert!(!fault.contains("synthetic-"), "{fault}");
  assert!(mask.mask_str(SECRETS[2]).is_some());
}
