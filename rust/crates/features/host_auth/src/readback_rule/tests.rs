use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::config::BrowserLoginConfig;
use tempfile::TempDir;

use super::*;

const HOME: &str = "/opt/profile";

/// The OpenSSH client, by its absolute path. A bare `ssh` resolves through PATH, and an agent's ssh guard on PATH
/// prepends `-o BatchMode=yes` to every call, so the load check's `ssh -G` would report that option instead of the
/// test's own. The load check runs `ssh -G -F none`, which reads neither the user's nor the system's ssh configuration.
const SYSTEM_SSH: &str = "/usr/bin/ssh";

fn kube_file() -> String {
  format!("{HOME}/{READBACK_KUBECONFIG}")
}

fn login(name: &str, login_command: &[&str], readback_command: &[&str]) -> BrowserLoginConfig {
  BrowserLoginConfig {
    name: name.to_string(),
    label: name.to_string(),
    host: None,
    login_command: login_command.iter().map(|word| word.to_string()).collect(),
    approval_url_pattern: "https://device\\.example\\S*".to_string(),
    readback_command: readback_command.iter().map(|word| word.to_string()).collect(),
    use_pty: false,
    enter_after_pattern: None,
    user_code_pattern: None,
    input_prompt: None,
    lifetime_sec: None,
    on_demand: false,
    claude_config_dir: None,
  }
}

fn facts() -> RuleFacts {
  RuleFacts::new(
    PathBuf::from(HOME),
    &[login("other", &["/bin/echo", "login-now"], &["/bin/true"])],
    &[],
  )
}

fn run_exec(
  facts: &RuleFacts,
  program: &str,
  args: &[String],
  env: &[(String, String)],
) -> Result<(), Refusal> {
  judge_exec(facts, program, args, env, Some(Path::new("/")))
}

/// The rule that refuses a row's readback at load, and the load text, or `None` when the readback passes.
fn load_refusal(readback: &[&str]) -> Option<(&'static str, String)> {
  // A login program no readback here runs, so only the rule under test can refuse the readback.
  let logins = [login("row", &["/opt/vendor/bin/login-now"], readback)];
  let facts = RuleFacts::new(PathBuf::from(HOME), &logins, &[]);
  let text = check_load(&facts, &logins).err()?;
  let rule = ["R0", "R1", "R1h", "R2", "R3", "R4"]
    .into_iter()
    .find(|rule| text.contains(&format!("(rule {rule})")))
    .expect("the load text names its rule");
  Some((rule, text))
}

#[test]
fn a_batch_mode_yes_ssh_call_and_the_read_only_kubectl_check_pass_the_load() {
  let ssh = load_refusal(&[
    SYSTEM_SSH,
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-n",
    "host1",
    "true",
  ]);
  assert!(ssh.is_none(), "the BatchMode yes call passes the load: {ssh:?}");
  let script = format!(
    "KUBECONFIG={}:/x/mgmt.yaml timeout 20 kubectl auth whoami >/dev/null 2>&1 || {{ echo no; exit 1; }}",
    kube_file()
  );
  assert!(load_refusal(&["/bin/sh", "-c", script.as_str()]).is_none());
}

#[test]
fn an_ssh_call_whose_effective_batch_mode_is_no_is_refused_at_load() {
  let (rule, text) =
    load_refusal(&[SYSTEM_SSH, "-T", "-n", "host1", "true"]).expect("the default is BatchMode no");
  assert_eq!(rule, "R1");
  assert!(text.contains("runs ssh with BatchMode no (rule R1)"), "{text}");
  // OpenSSH keeps the first value of a repeated option, so the earlier `no` is the effective one.
  let repeated = [SYSTEM_SSH, "-o", "BatchMode=no", "-o", "BatchMode=yes", "host1", "true"];
  assert_eq!(load_refusal(&repeated).expect("the first value is no").0, "R1");
}

#[test]
fn an_ssh_call_inside_a_wrapper_or_a_script_is_judged_too() {
  let wrapped = ["/usr/bin/env", "-u", "X", SYSTEM_SSH, "-n", "host1", "true"];
  assert_eq!(load_refusal(&wrapped).expect("env runs ssh").0, "R1");
  let script = format!("echo start; {SYSTEM_SSH} -n host1 true");
  assert_eq!(
    load_refusal(&["/bin/sh", "-c", script.as_str()]).expect("the script runs ssh").0,
    "R1"
  );
}

#[test]
fn a_kubectl_call_needs_the_read_only_kubeconfig_first_and_no_kubeconfig_flag() {
  let not_first = ["env", "KUBECONFIG=/x/mgmt.yaml", "kubectl", "auth", "whoami"];
  assert_eq!(load_refusal(&not_first).expect("the file is not first").0, "R2");
  let flagged = ["kubectl", "--kubeconfig=/x/mgmt.yaml", "get", "pods"];
  assert_eq!(load_refusal(&flagged).expect("--kubeconfig is refused").0, "R2");
}

#[test]
fn a_kubelogin_whose_effective_grant_is_not_authcode_keyboard_is_refused() {
  let plugin = |grants: &[&str]| -> Vec<String> {
    let mut words: Vec<String> =
      ["kubectl-oidc_login", "get-token"].iter().map(|word| word.to_string()).collect();
    words.extend(grants.iter().map(|grant| grant.to_string()));
    words
  };
  let refused_in_a_row = |words: Vec<String>| {
    let borrowed: Vec<&str> = words.iter().map(String::as_str).collect();
    load_refusal(&borrowed)
  };
  // Direct kubelogin is R3 at load, whatever its grant.
  assert_eq!(
    refused_in_a_row(plugin(&["--grant-type=authcode-keyboard"])).expect("direct").0,
    "R3"
  );
  // Run through kubectl's exec entry, the same plugin is judged by its grant at load too.
  let via_kubectl = |grants: &[&str]| {
    let mut words: Vec<String> =
      ["kubectl", "oidc-login", "get-token"].iter().map(|word| word.to_string()).collect();
    words.extend(grants.iter().map(|grant| grant.to_string()));
    words
  };
  for grants in [&[][..], &["--grant-type=authcode"][..], &["--grant-type=device-code"][..]] {
    let argv = via_kubectl(grants);
    let borrowed: Vec<&str> = argv.iter().map(String::as_str).collect();
    let (rule, text) = load_refusal(&borrowed).expect("the grant is not authcode-keyboard");
    assert_eq!(rule, "R4", "{text}");
  }
  // kubectl runs the plugin with the read-only kubeconfig first in KUBECONFIG, as every kubectl call here must.
  let kube = format!("KUBECONFIG={}", kube_file());
  let allowed =
    ["env", kube.as_str(), "kubectl", "oidc-login", "get-token", "--grant-type=authcode-keyboard"];
  let refused = load_refusal(&allowed);
  assert!(
    refused.is_none(),
    "authcode-keyboard neither listens nor sends a device code: {refused:?}"
  );
  // The last grant on the line decides: a later device-code overrides an earlier authcode-keyboard.
  let overridden = via_kubectl(&["--grant-type=authcode-keyboard", "--grant-type=device-code"]);
  let borrowed: Vec<&str> = overridden.iter().map(String::as_str).collect();
  assert_eq!(load_refusal(&borrowed).expect("the later grant is refused").0, "R4");
}

#[test]
fn a_kubelogin_plugin_is_judged_at_run_time_by_its_grant() {
  let facts = facts();
  let grant = |extra: &str| {
    run_exec(&facts, "/usr/bin/kubectl-oidc_login", &["get-token".into(), extra.into()], &[])
  };
  assert!(grant("--grant-type=authcode-keyboard").is_ok());
  assert_eq!(
    grant("--listen-address=127.0.0.1:8000").expect_err("the default grant listens").rule,
    "R4"
  );
  let through_kubectl =
    run_exec(&facts, "/usr/bin/kubectl", &["oidc-login".into(), "get-token".into()], &[]);
  assert_eq!(through_kubectl.expect_err("kubectl's oidc-login is the same plugin").rule, "R4");
}

#[test]
fn a_login_subcommand_is_refused_wherever_it_is_run() {
  let (rule, text) =
    load_refusal(&["/usr/bin/env", "-u", "X", "aws", "sso", "login", "--profile", "p"])
      .expect("aws sso login");
  assert_eq!(rule, "R4");
  assert!(text.contains("runs aws sso login"), "{text}");
  assert_eq!(
    load_refusal(&["/bin/sh", "-c", "gh auth refresh"]).expect("gh auth refresh in a script").0,
    "R4"
  );
  let remote = [SYSTEM_SSH, "-o", "BatchMode=yes", "-n", "host1", "env -u X databricks auth login"];
  assert_eq!(load_refusal(&remote).expect("the remote command runs a login").0, "R4");
  assert!(
    load_refusal(&["/bin/echo", "aws", "sso", "login"]).is_none(),
    "echo prints a login, it does not run one"
  );
}

#[test]
fn a_rancher_token_is_judged_by_its_auth_provider_at_run_time() {
  let facts = facts();
  let token = |provider: &str| {
    run_exec(
      &facts,
      "/usr/bin/rancher",
      &["token".into(), "--server=rancher.example".into(), provider.into()],
      &[],
    )
  };
  assert!(token("--auth-provider=readbackNoLogin").is_ok());
  assert_eq!(
    token("--auth-provider=oktaProvider").expect_err("another provider logs in").rule,
    "R4"
  );
}

#[test]
fn env_s_and_another_rows_login_command_are_refused_at_load() {
  assert_eq!(
    load_refusal(&["/usr/bin/env", "-S", "aws sso login"]).expect("env -S is not read").0,
    "R0"
  );
  let logins = [
    login("row", &["/bin/true"], &["/bin/echo", "login-now"]),
    login("other", &["/bin/echo", "login-now"], &["/bin/true"]),
  ];
  let text = check_load(&RuleFacts::new(PathBuf::from(HOME), &logins, &[]), &logins)
    .expect_err("the readback is another row's login command");
  assert!(
    text.contains(
      "browser_logins[0].readback_command: login 'row' runs the login command of 'other' (rule R0)"
    ),
    "{text}"
  );
}

#[test]
fn a_run_time_exec_of_ssh_reads_the_ssh_configuration() {
  let facts = facts();
  let refused = run_exec(
    &facts,
    SYSTEM_SSH,
    &["-F".into(), "/dev/null".into(), "-n".into(), "host1".into(), "true".into()],
    &[],
  )
  .expect_err("BatchMode defaults to no");
  assert_eq!(refused.rule, "R1");
  let passing = [
    "-F".into(),
    "/dev/null".into(),
    "-o".into(),
    "BatchMode=yes".into(),
    "-n".into(),
    "host1".into(),
    "true".into(),
  ];
  assert!(run_exec(&facts, SYSTEM_SSH, &passing, &[]).is_ok());
}

#[test]
fn a_runtime_ssh_check_uses_the_readback_home_and_working_directory() {
  let dir = TempDir::new().expect("temporary directory exists");
  let home = dir.path().join("home");
  let ssh_config = home.join(".ssh");
  let cwd = dir.path().join("cwd");
  let bin = dir.path().join("bin");
  fs::create_dir_all(&ssh_config).expect("the SSH config directory exists");
  fs::create_dir_all(&cwd).expect("the readback working directory exists");
  fs::create_dir_all(&bin).expect("the fake SSH directory exists");
  fs::write(ssh_config.join("allow"), "").expect("the HOME marker exists");
  fs::write(cwd.join("allow"), "").expect("the working-directory marker exists");
  let ssh = bin.join("ssh");
  charliebot_shell_harness::write_executable(
    &ssh,
    r#"#!/bin/sh
if [ -f "$HOME/.ssh/allow" ] && [ -f "allow" ]; then
  echo 'batchmode yes'
else
  echo 'batchmode no'
fi
"#,
  );
  let home = home.to_string_lossy().into_owned();
  let env = [("HOME".to_string(), home), ("PATH".to_string(), "/usr/bin:/bin".to_string())];

  assert!(
    judge_exec(
      &facts(),
      ssh.to_str().expect("the path is UTF-8"),
      &["example.test".into()],
      &env,
      Some(&cwd)
    )
    .is_ok()
  );
}

#[test]
fn a_login_command_is_matched_by_its_program_and_arguments() {
  let facts = facts();
  assert_eq!(
    run_exec(&facts, "/bin/echo", &["login-now".into()], &[]).expect_err("the login").rule,
    "R0"
  );
  assert!(run_exec(&facts, "/bin/echo", &["other".into()], &[]).is_ok());
}

#[test]
fn the_check_text_names_the_rule_and_says_the_sandbox_refused_it() {
  let refusal = Refusal {
    rule: "R1",
    what: "ssh with BatchMode no".to_string(),
    program: "/usr/bin/ssh".to_string(),
  };
  assert_eq!(
    refusal.check_text(),
    "the check ran ssh with BatchMode no (rule R1), so the sandbox refused it before it ran"
  );
}

#[test]
fn an_ssh_call_to_a_check_mode_host_passes_the_load_only_when_it_reuses_an_open_master() {
  let hosts = ["remote-host-c".to_string()];
  let load = |readback: &[&str]| {
    let logins = [login("row", &["/opt/vendor/bin/login-now"], readback)];
    check_load(&RuleFacts::new(PathBuf::from(HOME), &logins, &hosts), &logins).err()
  };
  let reuse = [
    SYSTEM_SSH,
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=/tmp/charliebot-r1h/%C",
    "-o",
    "ProxyCommand=false",
    "-n",
    "remote-host-c",
    "true",
  ];
  assert_eq!(load(&reuse), None, "a call that only reuses an open master passes");
  let opens = [SYSTEM_SSH, "-T", "-o", "BatchMode=yes", "-n", "remote-host-c", "true"];
  let text =
    load(&opens).expect("a call that can open a connection to the check-mode host is refused");
  assert!(text.contains("(rule R1h)"), "{text}");
  assert_eq!(
    load(&[SYSTEM_SSH, "-T", "-o", "BatchMode=yes", "-n", "host1", "true"]),
    None,
    "an unlisted host is not R1h's"
  );
}
