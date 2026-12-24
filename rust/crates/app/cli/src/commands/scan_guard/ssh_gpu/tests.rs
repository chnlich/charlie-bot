//! The ssh GPU guard's replay cases: each refused shape names the configured host, and each allowed shape passes.
//! Host and launcher names are synthetic.

use std::path::Path;

use charliebot_core::config::CONFIG_FILENAME;

use super::{Found, Guard, configured_guard, refusal_text, ssh_host};

const HOST: &str = "gpu-node-01";
const REFUSAL: &str = "Submit GPU jobs through the cluster queue.";

fn guard_check(command: &str) -> Option<Found> {
  let hosts = [HOST.to_string()];
  let launchers = ["train.entry".to_string()];
  let guard = Guard { hosts: &hosts, launchers: &launchers };
  guard.check_text(command, None).expect("the command reads")
}

fn refused(command: &str) -> Found {
  guard_check(command).unwrap_or_else(|| panic!("expected a refusal for: {command}"))
}

fn allowed(command: &str) {
  if let Some(found) = guard_check(command) {
    panic!("expected {command:?} to pass, refused with {found:?}");
  }
}

#[test]
fn a_timeout_wrapped_ssh_with_an_env_wrapped_cuda_value_is_refused() {
  let found = refused(
    "timeout 60 ssh -o BatchMode=yes gpu-node-01 'free -g | head -2; cd ~/dir && nohup taskset -c 0-3 nice -n 19 \
     env CUDA_VISIBLE_DEVICES=0 PYTHONDONTWRITEBYTECODE=1 /venv/bin/python -I cal.py > cal.log 2>&1 < /dev/null & \
     echo started'",
  );
  assert_eq!(found, Found { host: HOST.into(), trigger: "CUDA_VISIBLE_DEVICES=0".into() });
}

#[test]
fn a_second_ssh_in_a_compound_command_is_refused_after_a_benign_first_one() {
  refused(
    "ssh gpu-node-01 'tar -xzf -' < a.tgz && timeout 60 ssh -o BatchMode=yes gpu-node-01 'nohup taskset -c 0-3 \
     nice -n 19 env CUDA_VISIBLE_DEVICES=0 python cal.py'",
  );
}

#[test]
fn a_local_heredoc_is_data_and_an_ssh_subshell_after_it_is_refused() {
  refused(
    "cat > /tmp/cal.py <<'EOF'\nx = t.to(\"cuda\")\nCUDA_VISIBLE_DEVICES=0\nEOF\nscp /tmp/cal.py gpu-node-01:~/ ; \
     (ssh gpu-node-01 'nohup taskset -c 0-3 env CUDA_VISIBLE_DEVICES=0 python cal.py' &)",
  );
}

#[test]
fn systemd_run_with_a_bash_c_text_and_a_cuda_value_is_refused() {
  for value in ["0", "1"] {
    refused(&format!(
      "ssh gpu-node-01 'systemd-run --user --scope -q -p MemoryHigh=40G bash -c \"cd ~/dir && exec taskset -c 0-3 \
       nice -n 19 env CUDA_VISIBLE_DEVICES={value} python -m pytest tests -m gpu\"'"
    ));
  }
}

#[test]
fn systemd_run_setenv_forms_are_refused() {
  refused(
    "ssh gpu-node-01 'systemd-run --user --scope --setenv=CUDA_VISIBLE_DEVICES=0 python x.py'",
  );
  refused(
    "ssh gpu-node-01 'systemd-run --user --scope --setenv CUDA_VISIBLE_DEVICES=GPU-abc python x.py'",
  );
}

#[test]
fn an_export_and_a_bash_s_heredoc_with_a_cuda_value_are_refused() {
  refused("ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=0,1; python run.py'");
  let found =
    refused("ssh gpu-node-01 bash -s <<'EOF'\nCUDA_VISIBLE_DEVICES=0 python run.py\nEOF\n");
  assert_eq!(found.trigger, "CUDA_VISIBLE_DEVICES=0");
}

#[test]
fn a_configured_launcher_under_an_ssh_user_and_port_is_refused() {
  let found = refused("ssh user@gpu-node-01 -p 22003 'python -m train.entry cfg'");
  assert_eq!(found.trigger, "launcher train.entry");
}

#[test]
fn torchrun_and_the_pytest_gpu_marker_are_refused_without_a_clear() {
  refused("ssh gpu-node-01 'torchrun --nproc_per_node=2 train.py'");
  refused("ssh gpu-node-01 'pytest tests/t.py -m gpu'");
}

#[test]
fn an_earlier_empty_assignment_does_not_mask_a_later_cuda_value() {
  refused("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= echo ok; CUDA_VISIBLE_DEVICES=0 python run.py'");
}

#[test]
fn an_explicit_cpu_environment_carries_through_nested_shells() {
  allowed("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= bash -c \"torchrun train.py\"'");
  allowed(
    "ssh gpu-node-01 'systemd-run --setenv=CUDA_VISIBLE_DEVICES= bash -c \"python -m train.entry cfg\"'",
  );
  refused(
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= bash -c \"CUDA_VISIBLE_DEVICES=0 python run.py\"'",
  );
  allowed("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= bash -s' <<'EOF'\ntorchrun train.py\nEOF\n");
  refused(
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= bash -s' <<'EOF'\nCUDA_VISIBLE_DEVICES=0 python run.py\nEOF\n",
  );
  allowed(
    "ssh gpu-node-01 'echo ready && CUDA_VISIBLE_DEVICES= bash -s' <<'EOF'\ntorchrun train.py\nEOF\n",
  );
}

#[test]
fn nvidia_smi_and_the_queue_and_cpu_runs_pass() {
  allowed("ssh gpu-node-01 'nvidia-smi --query-gpu=index,memory.used --format=csv'");
  allowed("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= uv run --no-sync python -m inspect_tool --help'");
  allowed("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=\"\" python check.py'");
  allowed("ssh gpu-node-01 \"CUDA_VISIBLE_DEVICES='' python check.py\"");
  allowed("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=-1 python check.py'");
  allowed(
    "ssh gpu-node-01 'job-queue submit --command \"CUDA_VISIBLE_DEVICES=0 python train.py\"'",
  );
  allowed("ssh gpu-node-01 'grep CUDA_VISIBLE_DEVICES=0 run.log'");
  allowed("ssh gpu-node-01 'echo CUDA_VISIBLE_DEVICES=0'");
}

#[test]
fn a_direct_interpreter_without_a_clear_is_refused() {
  refused("ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=; env -i python3 check.py'");
  refused("ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= env -u CUDA_VISIBLE_DEVICES pytest'");
  allowed("ssh gpu-node-01 'env -i CUDA_VISIBLE_DEVICES= python3 check.py'");
  for command in [
    "ssh gpu-node-01 'python3 check.py'",
    "ssh gpu-node-01 'python3 -c \"import json\"'",
    "ssh gpu-node-01 '/venv/bin/python3.11 run.py'",
    "ssh gpu-node-01 'uv run python check.py'",
    "ssh gpu-node-01 'pytest tests/t.py'",
    "ssh gpu-node-01 'pytest tests/t.py -m \"not gpu\"'",
    "ssh gpu-node-01 'bash -c \"python3 check.py\"'",
    "ssh gpu-node-01 'bash -s' <<'EOF'\npython3 check.py\nEOF\n",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; CUDA_VISIBLE_DEVICES=0 python3 check.py'",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; export CUDA_VISIBLE_DEVICES=0; python3 check.py'",
    "ssh gpu-node-01 'env CUDA_VISIBLE_DEVICES=0 python3 check.py'",
    "ssh gpu-node-01 'systemd-run --setenv=CUDA_VISIBLE_DEVICES=0 python3 check.py'",
  ] {
    refused(command);
  }
}

#[test]
fn a_direct_interpreter_with_a_clear_passes() {
  for command in [
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=\"\" python3 check.py'",
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES= uv run python check.py'",
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=-1 pytest tests/t.py'",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; python3 check.py'",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=-1; pytest tests/t.py'",
    "ssh gpu-node-01 'env CUDA_VISIBLE_DEVICES= python3 check.py'",
    "ssh gpu-node-01 'systemd-run --setenv=CUDA_VISIBLE_DEVICES= python3 check.py'",
    "ssh gpu-node-01 'bash -c \"CUDA_VISIBLE_DEVICES= python3 check.py\"'",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; bash -c \"python3 check.py\"'",
    "ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; bash -s' <<'EOF'\npython3 check.py\nEOF\n",
    "ssh other-host 'python3 check.py'",
    "ssh gpu-node-01 'nvidia-smi'",
    "ssh gpu-node-01 'job-queue submit --command \"CUDA_VISIBLE_DEVICES=0 python train.py\"'",
    "python3 check.py",
    "uv run python check.py",
  ] {
    allowed(command);
  }
}

#[test]
fn a_clear_in_a_substitution_does_not_leak_to_the_parent_shell() {
  refused("ssh gpu-node-01 'declare CUDA_VISIBLE_DEVICES=; python3 check.py'");
  refused("ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES= | cat; python3 check.py'");
  refused("ssh gpu-node-01 'x=$(export CUDA_VISIBLE_DEVICES=\"\"); python3 check.py'");
  allowed("ssh gpu-node-01 'export CUDA_VISIBLE_DEVICES=\"\"; x=$(python3 check.py)'");
}

#[test]
fn scp_an_unconfigured_host_and_a_local_heredoc_pass() {
  allowed("scp local.py gpu-node-01:~/dir/");
  allowed("ssh other-host 'CUDA_VISIBLE_DEVICES=0 python train.py'");
  allowed("cat > /tmp/x.py <<'EOF'\nimport os\nCUDA_VISIBLE_DEVICES=0\nEOF\n");
  allowed("CUDA_VISIBLE_DEVICES=0 python run.py");
}

#[test]
fn a_shell_c_text_on_the_local_side_is_read_for_its_ssh_calls() {
  refused("bash -c \"ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=0 python run.py'\"");
}

#[test]
fn case_arm_commands_are_checked_on_both_sides_of_ssh() {
  refused("case $x in a) ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=0 python run.py' ;; esac");
  refused("ssh gpu-node-01 'case $x in a) CUDA_VISIBLE_DEVICES=0 python run.py ;; esac'");
  refused(
    "ssh gpu-node-01 'case $x in a) echo ok;; b) case $y in c) CUDA_VISIBLE_DEVICES=0 python run.py;; esac;; esac'",
  );
  refused(
    "for x in a; do case $x in a) ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=0 python run.py';; esac; done",
  );
  refused("ssh gpu-node-01 'case $x in a) echo ok ;;& b) torchrun run.py ;& c) echo ok;; esac'");
  refused(
    "ssh gpu-node-01 'case $x in a) n=$((n+$(CUDA_VISIBLE_DEVICES=0 python run.py)));; esac'",
  );
}

#[test]
fn benign_case_constructs_pass() {
  for script in [
    "while read p; do case \"$seen\" in *\" $p \"*) ;; *) seen=\"$seen$p \"; n=$((n+1));; esac; done",
    "for p in a b; do case \"$seen\" in *\" $p \"*) ;; *) seen=\"$seen$p \"; n=$((n+1));; esac; done",
    "case \"$ST\" in *ready*) ;; *) echo \"NOT_READY\"; break;; esac",
    "case \"$t\" in *\"2026-12-05 06:4\"*) echo \"$u $t\";; esac",
    "case $f in *.json|*result*|*status*|*exit*) echo \"== $f\";; esac",
    "case $x in (a|b) echo ok;; esac",
    "case $x in (esac) echo ok;; a|esac) echo ok;; esac",
    "case $x in a) case $y in b) echo ok;; esac;; *) echo ok;; esac",
    "case $x in a) echo ok; esac",
  ] {
    allowed(&format!("ssh gpu-node-01 '{script}'"));
  }
}

#[test]
fn an_unparsable_remote_text_is_an_error_not_a_pass() {
  let hosts = [HOST.to_string()];
  let guard = Guard { hosts: &hosts, launchers: &[] };
  let error =
    guard.check_text("ssh gpu-node-01 'echo \"open", None).expect_err("the text does not read");
  assert!(error.contains("never closed"), "{error}");
}

#[test]
fn an_unknown_ssh_option_is_an_error() {
  let hosts = [HOST.to_string()];
  let guard = Guard { hosts: &hosts, launchers: &[] };
  let error = guard.check_text("ssh -Z gpu-node-01 x", None).expect_err("the option is unknown");
  assert!(error.contains("-Z"), "{error}");
}

#[test]
fn the_destination_is_matched_without_user_or_brackets() {
  assert_eq!(ssh_host("user@gpu-node-01"), "gpu-node-01");
  assert_eq!(ssh_host("[2001:db8::1]"), "2001:db8::1");
  assert_eq!(ssh_host("gpu-node-01"), "gpu-node-01");
}

#[test]
fn the_refusal_names_the_host_the_trigger_and_the_configured_text() {
  let text = refusal_text(&refused("ssh gpu-node-01 'torchrun x.py'"), REFUSAL);
  assert!(text.contains(HOST) && text.contains("torchrun") && text.contains(REFUSAL), "{text}");
}

#[test]
fn an_unset_or_missing_config_leaves_the_guard_off() {
  let home = tempfile::tempdir().expect("temporary home");
  assert!(configured_guard(home.path()).expect("a missing config is off").is_none());
}

#[test]
fn a_configured_guard_loads_its_hosts_and_a_malformed_file_is_an_error() {
  let home = tempfile::tempdir().expect("temporary home");
  write_config(
    home.path(),
    "ssh_gpu_guard:\n  hosts: [gpu-node-01]\n  refusal: Submit GPU jobs through the cluster queue.\n",
  );
  let guard = configured_guard(home.path()).expect("the config loads").expect("the guard is on");
  assert_eq!(guard.hosts, [HOST]);

  write_config(home.path(), "ssh_gpu_guard:\n  hosts: [gpu-node-01]\n");
  let error = configured_guard(home.path()).expect_err("a host without a refusal is refused");
  assert!(error.contains("refusal is required"), "{error}");
}

#[test]
fn a_config_with_no_hosts_leaves_the_guard_off() {
  let home = tempfile::tempdir().expect("temporary home");
  write_config(home.path(), "ssh_gpu_guard:\n  launchers: [train.entry]\n");
  assert!(configured_guard(home.path()).expect("the config loads").is_none());
}

fn write_config(home: &Path, yaml: &str) {
  std::fs::write(home.join(CONFIG_FILENAME), yaml).expect("write the config");
}
