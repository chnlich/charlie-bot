//! The shared-venv rule: refuses a Bash command that puts a virtual environment in a shared checkout under
//! `paths.workspace_dirs`. The command may set `UV_PROJECT_ENVIRONMENT`, set `VIRTUAL_ENV` for `uv` or `pip`, run `uv
//! run` or `uv sync` in a shared checkout, which uses the checkout's `.venv` unless the command says otherwise, or
//! create a venv with `uv venv`, `python -m venv`, `virtualenv` or `pyvenv`, with the venv's path in the shared checkout.
//! A `uv venv` with no path makes `.venv` in its directory. A task worktree under `paths.worktree_dir` is the caller's
//! own, so its venvs pass, and so do venvs in a session scratch path.

use std::ffi::OsString;
use std::path::Path;

use super::checkouts::{self, Roots, absolute, utf8};
use super::command::uv_run_options;
use super::tmp_env::{VENV_ARG_OPTIONS, operands, tool_call};
use charliebot_core::paths::{VENV_DIR_NAME, VIRTUAL_ENV_ENV};

#[cfg(test)]
mod tests;

const UV_PROJECT_ENVIRONMENT: &str = "UV_PROJECT_ENVIRONMENT";

/// The `uv` options that name the project directory: `--directory` changes to it, and `--project` names it.
const UV_PROJECT_OPTIONS: &[&str] = &["--directory", "--project"];

/// The refusal for a Bash command that puts a virtualenv in a shared checkout, or `None` when the command runs.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  match check(command, cwd, &checkouts::process_env, checkouts::roots) {
    Ok(reason) => reason,
    Err(error) => {
      Some(format!("shared_venv guard could not check this command, so it refuses it: {error}"))
    }
  }
}

/// The verdict for `command` run in `cwd`. The roots are read only when the command names a venv path.
fn check(
  command: &str,
  cwd: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
  roots: impl FnOnce() -> Result<Roots, String>,
) -> Result<Option<String>, String> {
  let mut paths = Vec::new();
  for run in checkouts::runs(command, cwd, process_env)? {
    for (name, value) in &run.env {
      let names_venv = name == UV_PROJECT_ENVIRONMENT
        || (name == VIRTUAL_ENV_ENV
          && tool_call(&run.argv).is_some_and(|(tool, _)| matches!(tool, "uv" | "pip" | "pip3")));
      if names_venv && let Some(path) = absolute(value, &run.dir) {
        paths.push(path);
      }
    }
    for stage in &run.stages {
      if let Some(path) = uv_project_venv(stage, &run.env, &run.dir, process_env)? {
        paths.push(path);
        break;
      }
    }
    paths.extend(created_venv_paths(&run.argv, &run.dir));
  }
  if paths.is_empty() {
    return Ok(None);
  }
  let roots = roots()?;
  Ok(paths.iter().find(|path| roots.is_shared(Path::new(path))).map(|path| refusal_text(path)))
}

/// The venv that a `uv run` or `uv sync` stage uses, when its command sets no other: `UV_PROJECT_ENVIRONMENT` names it,
/// and `--active` names `VIRTUAL_ENV`. Otherwise it is `.venv` in the project directory, which `--project` or
/// `--directory` names and which defaults to `dir`. `--no-project` runs with no project venv. `None` when the stage is
/// not such a command, or the path is not known.
fn uv_project_venv(
  stage: &[String],
  env: &[(String, String)],
  dir: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<String>, String> {
  let Some((tool, args)) = tool_call(stage) else {
    return Ok(None);
  };
  if tool != "uv" {
    return Ok(None);
  }
  let Some((subcommand, rest)) = args.split_first() else {
    return Ok(None);
  };
  let options: &[String] = match subcommand.as_str() {
    "run" => uv_run_options(stage).unwrap_or(&[]),
    "sync" => rest,
    _ => return Ok(None),
  };
  if options.iter().any(|option| option == "--no-project") {
    return Ok(None);
  }
  if let Some(venv) = effective(env, UV_PROJECT_ENVIRONMENT, process_env)? {
    return Ok(absolute(&venv, dir));
  }
  if options.iter().any(|option| option == "--active")
    && let Some(venv) = effective(env, VIRTUAL_ENV_ENV, process_env)?
  {
    return Ok(absolute(&venv, dir));
  }
  let Some(project) = project_dir(options, dir) else {
    return Ok(None);
  };
  Ok(absolute(VENV_DIR_NAME, &project))
}

/// The project directory that `uv` options name: the last `--directory` or `--project`, relative to `dir`, or `dir`.
fn project_dir(options: &[String], dir: &str) -> Option<String> {
  let mut named = None;
  let mut index = 0;
  while let Some(option) = options.get(index) {
    index += 1;
    if UV_PROJECT_OPTIONS.contains(&option.as_str()) {
      named = Some(options.get(index)?.as_str());
      index += 1;
    } else if let Some(value) =
      UV_PROJECT_OPTIONS.iter().find_map(|name| option.strip_prefix(&format!("{name}=")))
    {
      named = Some(value);
    }
  }
  match named {
    Some(value) => absolute(value, dir),
    None => absolute(dir, "/"),
  }
}

/// The value that the command gives `name`: its last assignment, or else the process's.
fn effective(
  env: &[(String, String)],
  name: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<String>, String> {
  match env.iter().rev().find(|(set, _)| set == name) {
    Some((_, value)) => Ok(Some(value.clone())),
    None => process_env(name).map(|value| utf8(name, value)).transpose(),
  }
}

/// The paths of the venvs that one command creates: the operands of a venv creator, or the default `.venv` of a bare
/// `uv venv`.
fn created_venv_paths(argv: &[String], dir: &str) -> Vec<String> {
  let Some((tool, args)) = tool_call(argv) else {
    return Vec::new();
  };
  let named = match tool {
    "uv" if args.first().is_some_and(|word| word == "venv") => {
      operands(&args[1..], VENV_ARG_OPTIONS)
    }
    "pyvenv" | "virtualenv" | "venv" => operands(args, VENV_ARG_OPTIONS),
    _ => return Vec::new(),
  };
  if named.is_empty() {
    return if tool == "uv" {
      absolute(VENV_DIR_NAME, dir).into_iter().collect()
    } else {
      Vec::new()
    };
  }
  named.into_iter().filter_map(|operand| absolute(operand, dir)).collect()
}

fn refusal_text(path: &str) -> String {
  format!(
    "This command points a virtual environment at {path}, a shared checkout under paths.workspace_dirs. Do not set \
     UV_PROJECT_ENVIRONMENT, VIRTUAL_ENV or a venv path inside a shared checkout: put the environment in the run's own \
     task worktree under paths.worktree_dir, or in a session scratch directory."
  )
}
