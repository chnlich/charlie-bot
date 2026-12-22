//! The tmpfs environment guard's cases: each refused shape names its tmpfs path, and each allowed shape passes. Paths
//! and names are synthetic.

use charliebot_core::paths::XDG_CACHE_HOME_ENV;

use super::refusal;

const CWD: &str = "/home/user/worktree";

fn refused(command: &str) -> String {
  refused_in(command, CWD)
}

fn refused_in(command: &str, cwd: &str) -> String {
  refusal(command, cwd).unwrap_or_else(|| panic!("expected a refusal for: {command}"))
}

fn allowed(command: &str) {
  allowed_in(command, CWD);
}

fn allowed_in(command: &str, cwd: &str) {
  if let Some(reason) = refusal(command, cwd) {
    panic!("expected {command:?} to pass, refused with {reason:?}");
  }
}

#[test]
fn a_cache_or_environment_variable_under_a_tmpfs_root_is_refused() {
  for name in [
    "UV_CACHE_DIR",
    "UV_PROJECT_ENVIRONMENT",
    "VIRTUAL_ENV",
    "PIP_CACHE_DIR",
    XDG_CACHE_HOME_ENV,
    "PYTHONPYCACHEPREFIX",
  ] {
    let reason = refused(&format!("{name}=/tmp/synthetic-cache uv sync"));
    assert!(reason.contains("/tmp/synthetic-cache"), "{name}: {reason}");
  }
  assert!(
    refused("UV_CACHE_DIR=/dev/shm/synthetic-cache uv sync").contains("/dev/shm/synthetic-cache")
  );
  assert!(
    refused("PIP_CACHE_DIR=/run/shm/synthetic-cache pip install x")
      .contains("/run/shm/synthetic-cache")
  );
}

#[test]
fn an_assignment_that_is_exported_bare_or_given_to_env_is_refused() {
  assert!(
    refused("export UV_PROJECT_ENVIRONMENT=/tmp/synthetic-env").contains("/tmp/synthetic-env")
  );
  assert!(refused("UV_CACHE_DIR=/tmp/synthetic-cache").contains("/tmp/synthetic-cache"));
  assert!(
    refused("env VIRTUAL_ENV=/run/shm/synthetic-env python -c 1")
      .contains("/run/shm/synthetic-env")
  );
  assert!(
    refused("nohup env UV_CACHE_DIR=/tmp/synthetic-cache uv sync").contains("/tmp/synthetic-cache")
  );
}

#[test]
fn tmpdir_and_a_cache_under_home_pass() {
  allowed("TMPDIR=/tmp/synthetic-scratch uv sync");
  allowed("TMPDIR=/dev/shm/synthetic-scratch pytest -q");
  allowed("UV_CACHE_DIR=/home/user/.cache/uv uv sync");
  allowed("UV_CACHE_DIR=$HOME/cache uv sync");
}

#[test]
fn a_virtualenv_creator_with_a_tmpfs_target_is_refused() {
  assert!(refused("uv venv /tmp/synthetic-venv").contains("/tmp/synthetic-venv"));
  assert!(
    refused("uv venv --python 3.12 /dev/shm/synthetic-venv").contains("/dev/shm/synthetic-venv")
  );
  assert!(refused("python3 -m venv /tmp/synthetic-venv").contains("/tmp/synthetic-venv"));
  assert!(
    refused("python3 -m virtualenv /run/shm/synthetic-venv").contains("/run/shm/synthetic-venv")
  );
  assert!(refused("virtualenv /tmp/synthetic-venv").contains("/tmp/synthetic-venv"));
  assert!(refused("pyvenv /tmp/synthetic-venv").contains("/tmp/synthetic-venv"));
  assert!(refused_in("uv venv", "/tmp/synthetic-work").contains("/tmp/synthetic-work/.venv"));
  allowed_in("python3 -m venv", "/tmp/synthetic-work");
  allowed_in("virtualenv", "/tmp/synthetic-work");
  allowed_in("pyvenv", "/tmp/synthetic-work");
}

#[test]
fn a_relative_venv_target_under_a_tmp_directory_is_refused() {
  assert!(refused("cd /tmp/synthetic-work && uv venv .venv").contains("/tmp/synthetic-work/.venv"));
  assert!(
    refused("cd /tmp/synthetic-work && python3 -m venv env").contains("/tmp/synthetic-work/env")
  );
  assert!(refused_in("uv venv", "/tmp/synthetic-work").contains("/tmp/synthetic-work/.venv"));
  allowed_in("uv venv .venv", CWD);
  allowed("cd /home/user/project && uv venv .venv");
  assert!(
    refused("env -C /tmp/synthetic-work uv venv .venv").contains("/tmp/synthetic-work/.venv")
  );
  assert!(
    refused("env --chdir=/dev/shm/synthetic-work uv venv .venv")
      .contains("/dev/shm/synthetic-work/.venv")
  );
  allowed("env -C /home/user/project uv venv .venv");
}

#[test]
fn subshell_directory_changes_do_not_leak_to_the_parent_or_a_sibling() {
  allowed("(cd /tmp/synthetic-work && echo done); uv venv .venv");
  allowed("(cd /tmp/synthetic-work); (uv venv .venv)");
  assert!(
    refused("cd /tmp/synthetic-work && (uv venv .venv)").contains("/tmp/synthetic-work/.venv")
  );
}

#[test]
fn a_package_cache_or_target_flag_under_a_tmpfs_root_is_refused() {
  assert!(refused("uv --cache-dir /tmp/synthetic-cache sync").contains("/tmp/synthetic-cache"));
  assert!(
    refused("uv run --cache-dir=/tmp/synthetic-cache pytest").contains("/tmp/synthetic-cache")
  );
  assert!(refused("uv pip install --target /tmp/synthetic-lib pkg").contains("/tmp/synthetic-lib"));
  assert!(refused("pip install --target /tmp/synthetic-lib pkg").contains("/tmp/synthetic-lib"));
  assert!(refused("pip3 install -t /tmp/synthetic-lib pkg").contains("/tmp/synthetic-lib"));
  assert!(
    refused("pip --cache-dir=/dev/shm/synthetic-cache install x")
      .contains("/dev/shm/synthetic-cache")
  );
  assert!(
    refused("pip install --prefix /run/shm/synthetic-prefix x")
      .contains("/run/shm/synthetic-prefix")
  );
  assert!(
    refused("python3 -m pip install --root /tmp/synthetic-root x").contains("/tmp/synthetic-root")
  );
}

#[test]
fn package_flags_in_arguments_to_other_commands_pass() {
  allowed("echo uv --cache-dir /tmp/synthetic-cache");
  allowed("printf '%s\\n' pip --target /tmp/synthetic-target");
}

#[test]
fn an_ln_that_joins_a_tmpfs_path_and_a_venv_name_is_refused() {
  assert!(refused("ln -s /tmp/synthetic-venv .venv").contains("/tmp/synthetic-venv"));
  allowed("ln -s /tmp/synthetic-data.txt link.txt");
  allowed("ln -s ../shared/.venv .venv");
}

#[test]
fn a_mkdir_of_a_venv_or_cache_directory_under_tmpfs_is_refused_but_pytest_caches_pass() {
  assert!(refused("mkdir -p /tmp/synthetic-venv").contains("/tmp/synthetic-venv"));
  assert!(refused("mkdir -p /tmp/synthetic-cache").contains("/tmp/synthetic-cache"));
  assert!(refused("mkdir -p /dev/shm/synthetic-cache").contains("/dev/shm/synthetic-cache"));
  allowed("mkdir -p /tmp/foo-pytest-cache");
  allowed("mkdir -p /tmp/synthetic-scratch");
  allowed("mkdir -p ~/scripts/20261207_synthetic/cache-notes");
}

#[test]
fn running_a_program_of_a_tmpfs_venv_is_refused() {
  assert!(
    refused("/tmp/synthetic-venv/bin/python -m pytest").contains("/tmp/synthetic-venv/bin/python")
  );
  assert!(refused("/tmp/x/.venv/bin/pip install a").contains("/tmp/x/.venv/bin/pip"));
  assert!(
    refused("/dev/shm/synthetic-venv/bin/uv sync").contains("/dev/shm/synthetic-venv/bin/uv")
  );
  assert!(refused("cd /tmp/x && .venv/bin/pytest").contains("/tmp/x/.venv/bin/pytest"));
  assert!(
    refused("source /tmp/synthetic-venv/bin/activate").contains("/tmp/synthetic-venv/bin/activate")
  );
  assert!(
    refused(". /dev/shm/synthetic-venv/bin/activate")
      .contains("/dev/shm/synthetic-venv/bin/activate")
  );
}

#[test]
fn inspecting_or_cleaning_a_tmpfs_venv_passes() {
  allowed("rm -rf /tmp/synthetic-venv");
  allowed("rm -rf /tmp/synthetic-venv/bin/python");
  allowed("ls /tmp/synthetic-venv/bin/python");
  allowed("du -sh /tmp/synthetic-venv");
  allowed("df --human-readable /tmp/synthetic-work");
  allowed("stat /tmp/synthetic-venv/bin/python");
  allowed("readlink -f /tmp/synthetic-venv/bin/python");
  allowed("find /tmp/synthetic-venv -maxdepth 2 -name python");
  allowed("cat /tmp/synthetic-venv/pyvenv.cfg");
}

#[test]
fn inline_code_that_creates_a_venv_under_tmpfs_is_refused() {
  assert!(
    refused("python3 -c 'import venv; venv.create(\"/tmp/synthetic-env\")'")
      .contains("/tmp/synthetic-env")
  );
  assert!(
    refused("python3 -c 'import virtualenv; virtualenv.cli_run([\"/dev/shm/synthetic-env\"])'")
      .contains("/dev/shm/synthetic-env")
  );
  allowed("python3 -c 'import venv; print(venv.__name__)'");
  allowed(r#"python3 -c 'venv.create("/home/user/env"); print("/tmp/synthetic-output")'"#);
  allowed(r#"python3 -c 'print("venv.create(/tmp/synthetic-env)")'"#);
  allowed(r#"python3 -c 'virtualenv.cli_run(["--prompt", "/tmp/synthetic-prompt"])'"#);
  assert!(
    refused_in(r#"python3 -c 'venv.create("relative-env")'"#, "/tmp/synthetic-work")
      .contains("/tmp/synthetic-work/relative-env")
  );
}

#[test]
fn pytest_temporary_and_cache_paths_pass() {
  allowed("python3 -m pytest --basetemp=/tmp/synthetic-pt -o cache_dir=/tmp/synthetic-pc");
  allowed("pytest --cache-dir=/tmp/synthetic-pc tests/");
  allowed("uv run pytest --cache-dir=/tmp/synthetic-pc tests/");
  allowed("TMPDIR=/tmp/synthetic-scratch pytest -q");
}

#[test]
fn small_disposable_files_and_logs_under_tmp_pass() {
  allowed("python3 build_check.py > /tmp/synthetic-output.log 2>&1");
  allowed("cat > /tmp/synthetic_generate.py <<'PY'\nimport venv\nvenv.create('/tmp/x')\nPY");
  allowed("mktemp -d");
  allowed("charliebot land --body-file /tmp/synthetic-body.md");
  allowed("cd /tmp/synthetic-work && python3 check.py");
}

#[test]
fn wrappers_shells_ssh_and_option_texts_are_read() {
  assert!(
    refused("timeout 60 uv --cache-dir /tmp/synthetic-cache sync").contains("/tmp/synthetic-cache")
  );
  assert!(
    refused("bash -lc 'UV_CACHE_DIR=/tmp/synthetic-cache uv sync'")
      .contains("/tmp/synthetic-cache")
  );
  assert!(
    refused("run.sh -- bash -c 'UV_CACHE_DIR=/tmp/synthetic-cache uv x'")
      .contains("/tmp/synthetic-cache")
  );
  assert!(
    refused("tool --cmd 'UV_CACHE_DIR=/tmp/synthetic-cache uv sync'")
      .contains("/tmp/synthetic-cache")
  );
  assert!(
    refused("ssh build-host \"UV_CACHE_DIR=/tmp/synthetic-cache uv sync\"")
      .contains("/tmp/synthetic-cache")
  );
  assert!(refused("ssh build-host 'uv venv /tmp/synthetic-venv'").contains("/tmp/synthetic-venv"));
  allowed("ssh build-host 'df --human-readable /tmp/synthetic-work'");
  allowed("ssh build-host 'uv venv .venv'");
}

#[test]
fn a_refusal_names_the_placement_and_the_default_cache() {
  let reason = refused("UV_CACHE_DIR=/tmp/synthetic-cache uv sync");
  assert!(reason.contains("~/scripts/<YYYYMMDD>_<slug>/"), "{reason}");
  assert!(reason.contains("~/tools/"), "{reason}");
  assert!(reason.contains("default location"), "{reason}");
  assert!(reason.contains("pytest temporary directories"), "{reason}");
}

#[test]
fn a_command_that_names_no_root_and_runs_outside_them_passes() {
  allowed("cargo test --workspace --locked");
  allowed("uv venv .venv");
  allowed("cd /home/user/project && pytest tests/");
}
