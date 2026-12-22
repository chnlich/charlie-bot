//! The `preflight-charlie-code` command, against a
//! scratch home: every failure line keeps its wording and exit 1, and a healthy option prints the
//! `OK:` line and exits 0.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;

use charliebot_shell_harness::{self as harness, Run, Sandbox};
use serde_json::json;

/// The flags a healthy `charlie-code --help` prints, in the order the contract check requires.
const HELP_TEXT: &str = "usage: charlie-code [--json] [--model MODEL] [--api-base URL] [--resume ID] [--context-window N] \
   [--task-file PATH] [--timeout-seconds S] [--reset-note TEXT]";

const REINSTALL: &str = "reinstall charlie-code (uv tool install -e ~/workspace/charlie-code)";

/// A stub `charlie-code` whose `--help` prints the full contract, in the sandbox stub directory.
fn stub_charlie_code(sandbox: &Sandbox, body: &str) -> PathBuf {
  sandbox.stub("charlie-code", body);
  sandbox.bin().join("charlie-code")
}

fn healthy_help_stub() -> String {
  format!(
    "if [ \"${{1:-}}\" = \"--help\" ]; then\n  printf '%s\\n' '{HELP_TEXT}'\n  exit 0\nfi\nexit 3\n"
  )
}

/// A scratch home whose config names one `charlie-code` option pointing at `api_base`.
fn config_home(sandbox: &Sandbox, api_base: &str) -> PathBuf {
  let home = sandbox.dir("home");
  std::fs::write(
    home.join("config.yaml"),
    format!(
      "backends:\n  options:\n    - id: synthetic-cc\n      label: Synthetic Charlie Code\n      \
       type: charlie-code\n      model: synthetic-gateway/synthetic-model\n      api_base: {api_base}\n"
    ),
  )
  .expect("write the scratch config");
  home
}

/// The key the credentialed tests' `credentials.yaml` section holds.
const ENDPOINT_API_KEY: &str = "synthetic-endpoint-key";

/// A scratch home whose option names the `synthetic-endpoint` credential section holding `api_key`.
fn credentialed_config_home(sandbox: &Sandbox, api_base: &str, api_key: &str) -> PathBuf {
  let home = config_home(sandbox, api_base);
  let mut config =
    std::fs::read_to_string(home.join("config.yaml")).expect("read the scratch config");
  config.push_str("      credential: synthetic-endpoint\n");
  std::fs::write(home.join("config.yaml"), config).expect("write the credentialed config");
  std::fs::write(
    home.join(charliebot_core::config::CREDENTIALS_FILENAME),
    format!("synthetic-endpoint:\n  api_key: {api_key}\n"),
  )
  .expect("write the scratch credentials");
  home
}

/// Runs the command against the sandbox: the stub directory leads a system-only PATH and
/// `HOME` is the sandbox root, so neither PATH nor `~/.local/bin` holds a stray charlie-code.
fn run_preflight(sandbox: &Sandbox, home: &Path, backend_id: &str) -> Run {
  let mut env = sandbox.env();
  env.insert(charliebot_core::home::CHARLIEBOT_HOME_ENV.to_string(), home.display().to_string());
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env.insert(
    "PATH".to_string(),
    format!("{}:/usr/local/bin:/usr/bin:/bin", sandbox.bin().display()),
  );
  let mut command = harness::command(env!("CARGO_BIN_EXE_charliebot"), &env);
  command.args(["preflight-charlie-code", backend_id]);
  harness::run(&mut command)
}

/// Serves `body` as one JSON `GET` answer on a loopback port, on a background thread.
fn serve_models(body: &serde_json::Value) -> String {
  let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback endpoint");
  let port = listener.local_addr().expect("the bound port").port();
  let body = body.to_string();
  thread::spawn(move || {
    let Ok((mut stream, _)) = listener.accept() else { return };
    let mut request = [0u8; 1024];
    let _ = stream.read(&mut request);
    let response = format!(
      "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
      body.len()
    );
    let _ = stream.write_all(response.as_bytes());
  });
  format!("http://127.0.0.1:{port}/v1")
}

/// Serves `body` as one JSON `GET` answer only to a request bearing `Bearer key`; any other request gets 401.
fn serve_models_requiring_key(key: &str, body: &serde_json::Value) -> String {
  let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback endpoint");
  let port = listener.local_addr().expect("the bound port").port();
  let expected = format!("authorization: bearer {key}");
  let body = body.to_string();
  thread::spawn(move || {
    let Ok((mut stream, _)) = listener.accept() else { return };
    let mut request = [0u8; 1024];
    let read = stream.read(&mut request).unwrap_or(0);
    let answered = String::from_utf8_lossy(&request[..read]).to_ascii_lowercase();
    let (status, payload) = if answered.contains(expected.as_str()) {
      ("200 OK", body.as_str())
    } else {
      ("401 Unauthorized", "")
    };
    let response = format!(
      "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
      payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
  });
  format!("http://127.0.0.1:{port}/v1")
}

#[test]
#[ignore = "integration"]
fn an_unknown_option_id_names_the_config_file() {
  let sandbox = Sandbox::new();
  let home = config_home(&sandbox, "http://127.0.0.1:9/v1");
  let run = run_preflight(&sandbox, &home, "no-such-id");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    format!(
      "option-missing: add a backends.options entry with id no-such-id and type charlie-code to \
       ${}/config.yaml\n",
      charliebot_core::home::CHARLIEBOT_HOME_ENV
    )
  );
  assert!(run.stdout.is_empty(), "{}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn a_non_charlie_code_option_is_refused_with_its_type() {
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  std::fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: synthetic-cc\n      label: Synthetic\n      type: codex\n      \
     model: synthetic-codex-1\n",
  )
  .expect("write the scratch config");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    format!(
      "option-missing: backend option synthetic-cc has type codex, not charlie-code; add a \
       backends.options entry with id synthetic-cc and type charlie-code to ${}/config.yaml\n",
      charliebot_core::home::CHARLIEBOT_HOME_ENV
    )
  );
}

#[test]
#[ignore = "integration"]
fn an_option_without_an_endpoint_is_refused_before_the_binary_resolves() {
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  std::fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: synthetic-cc\n      label: Synthetic\n      type: charlie-code\n      \
     model: synthetic-gateway/synthetic-model\n",
  )
  .expect("write the scratch config");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    "option-missing: charlie-code backend requires api_base (set api_base on its backends.options entry \
     in config.yaml)\n"
  );
}

#[test]
#[ignore = "integration"]
fn a_missing_binary_names_the_install_guidance() {
  let sandbox = Sandbox::new();
  let home = config_home(&sandbox, "http://127.0.0.1:9/v1");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  // The `binary-missing` line carries the bare install command, without the `reinstall charlie-code` prefix the
  // `binary-broken` line has.
  assert_eq!(
    run.stderr,
    "binary-missing: install charlie-code so it resolves on PATH or in ~/.local/bin \
     (uv tool install -e ~/workspace/charlie-code)\n"
  );
}

#[test]
#[ignore = "integration"]
fn a_failing_help_run_reports_its_first_stderr_line() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, "echo 'boom' >&2\nexit 3\n");
  let home = config_home(&sandbox, "http://127.0.0.1:9/v1");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(run.stderr, format!("binary-broken: boom; {REINSTALL}\n"));
}

#[test]
#[ignore = "integration"]
fn a_help_output_missing_a_contract_flag_is_refused() {
  let sandbox = Sandbox::new();
  stub_charlie_code(
    &sandbox,
    "if [ \"${1:-}\" = \"--help\" ]; then\n  printf '%s\\n' 'usage: charlie-code [--json]'\n  exit 0\nfi\nexit 3\n",
  );
  let home = config_home(&sandbox, "http://127.0.0.1:9/v1");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    "contract-missing: charlie-code --help lacks --task-file; update the charlie-code checkout and reinstall\n"
  );
}

#[test]
#[ignore = "integration"]
fn an_unreachable_endpoint_is_reported() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  // Port 9 on loopback answers nothing: the connect fails inside the 15 s budget.
  let home = config_home(&sandbox, "http://127.0.0.1:9/v1");
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.starts_with("model-not-served: http://127.0.0.1:9/v1/models unreachable ("),
    "{}",
    run.stderr
  );
}

#[test]
#[ignore = "integration"]
fn an_endpoint_without_the_model_is_reported() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  let api_base =
    serve_models(&json!({"data": [{"id": "synthetic-other"}, {"id": "synthetic-second"}]}));
  let home = config_home(&sandbox, &api_base);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  let url = format!("{api_base}/models");
  assert_eq!(
    run.stderr,
    format!(
      "model-not-served: {url} lists ['synthetic-other', 'synthetic-second']; fix the model field or the endpoint\n"
    )
  );
}

#[test]
#[ignore = "integration"]
fn a_credentialed_option_authenticates_the_models_request() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  let api_base =
    serve_models_requiring_key(ENDPOINT_API_KEY, &json!({"data": [{"id": "synthetic-model"}]}));
  let home = credentialed_config_home(&sandbox, &api_base, ENDPOINT_API_KEY);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.is_empty(), "{}", run.stderr);
  assert!(run.stdout.contains("serves synthetic-model"), "{}", run.stdout);
  assert!(!run.stdout.contains(ENDPOINT_API_KEY), "the key stays out of stdout: {}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn a_refused_credential_is_reported_as_an_auth_refusal() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  // The stub expects another key, so it refuses the one the option carries.
  let api_base = serve_models_requiring_key(
    "another-endpoint-key",
    &json!({"data": [{"id": "synthetic-model"}]}),
  );
  let home = credentialed_config_home(&sandbox, &api_base, ENDPOINT_API_KEY);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    format!(
      "auth-refused: {api_base}/models refused the credential (HTTP 401 Unauthorized); \
       check the api_key in credentials.yaml section 'synthetic-endpoint'\n"
    )
  );
  assert!(!run.stderr.contains(ENDPOINT_API_KEY), "the key stays out of stderr: {}", run.stderr);
}

#[test]
#[ignore = "integration"]
fn an_option_without_a_credential_sends_no_key_and_says_so_on_refusal() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  // The stub refuses every request that does not bear its key, so a pass would mean a header was sent.
  let api_base =
    serve_models_requiring_key(ENDPOINT_API_KEY, &json!({"data": [{"id": "synthetic-model"}]}));
  let home = config_home(&sandbox, &api_base);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_eq!(
    run.stderr,
    format!(
      "auth-refused: {api_base}/models refused the credential (HTTP 401 Unauthorized); the option names no \
       credentials.yaml section, so the request carried no key\n"
    )
  );
}

#[test]
#[ignore = "integration"]
fn a_healthy_option_prints_the_ok_line() {
  let sandbox = Sandbox::new();
  let stub = stub_charlie_code(&sandbox, &healthy_help_stub());
  let api_base = serve_models(&json!({"data": [{"id": "synthetic-model"}]}));
  let home = config_home(&sandbox, &api_base);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.is_empty(), "{}", run.stderr);
  // The endpoint serves the bare id: the litellm-style provider prefix is stripped at request time.
  assert_eq!(
    run.stdout,
    format!("OK: synthetic-cc -> {} serves synthetic-model at {api_base}\n", stub.display())
  );
}

#[test]
#[ignore = "integration"]
fn a_trailing_slash_on_the_endpoint_prints_the_rstripped_base() {
  let sandbox = Sandbox::new();
  stub_charlie_code(&sandbox, &healthy_help_stub());
  let api_base = format!("{}/", serve_models(&json!({"data": [{"id": "synthetic-model"}]})));
  let home = config_home(&sandbox, &api_base);
  let run = run_preflight(&sandbox, &home, "synthetic-cc");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.trim_end().ends_with(&format!("at {}", api_base.trim_end_matches('/'))),
    "{}",
    run.stdout
  );
}
