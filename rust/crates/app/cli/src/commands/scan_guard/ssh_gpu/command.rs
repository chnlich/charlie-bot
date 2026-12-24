//! Reads the GPU side of one simple command for the ssh GPU guard: the GPUs it selects through
//! `CUDA_VISIBLE_DEVICES`, whether it clears them, and whether it launches GPU work.
//!
//! The words of a command come from the shared `scan_guard::command` module.

use crate::commands::scan_guard::command::{Invocation, base_name, is_python, python_module};

/// The variable that selects the GPUs a process sees.
pub const CUDA_VISIBLE_DEVICES: &str = "CUDA_VISIBLE_DEVICES";

/// Whether `pytest` arguments select the `gpu` marker: a `-m` expression with `gpu` outside a `not`.
fn pytest_selects_gpu(args: &[String]) -> bool {
  let mut expressions = Vec::new();
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "-m" {
      expressions.extend(args.get(index + 1).map(String::as_str));
      index += 2;
    } else {
      if let Some(expression) = arg.strip_prefix("-m").filter(|_| !arg.starts_with("--")) {
        expressions.push(expression);
      }
      index += 1;
    }
  }
  expressions.iter().any(|expression| marker_selects_gpu(expression))
}

fn marker_selects_gpu(expression: &str) -> bool {
  let mut previous = "";
  let tokens =
    expression.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|t| !t.is_empty());
  for token in tokens {
    if token == "gpu" && previous != "not" {
      return true;
    }
    previous = token;
  }
  false
}

/// The name of the GPU a command selects through `CUDA_VISIBLE_DEVICES`, when the assignments set a non-empty value
/// other than `-1`. A value with a `$` expansion counts as a selection, since its text is not known here.
pub fn selected_gpus(assignments: &[(String, String)]) -> Option<String> {
  assignments
    .iter()
    .find(|(name, value)| name == CUDA_VISIBLE_DEVICES && !value.is_empty() && value != "-1")
    .map(|(name, value)| format!("{name}={value}"))
}

/// Whether the command clears the GPU selection: its last `CUDA_VISIBLE_DEVICES` assignment is empty or `-1`.
pub fn clears_gpus(env: &[(String, String)]) -> bool {
  env
    .iter()
    .rev()
    .find(|(name, _)| name == CUDA_VISIBLE_DEVICES)
    .is_some_and(|(_, value)| value.is_empty() || value == "-1")
}

/// The label of a command that launches GPU work on its own: `torchrun`, a distributed `python -m` launcher, `pytest`
/// with the `gpu` marker, or a configured launcher in command position, as `python -m <launcher>`, or under `uv run`.
pub fn gpu_launch(argv: &[String], launchers: &[String]) -> Option<String> {
  let name = argv.first()?;
  if base_name(name) == "torchrun" {
    return Some("torchrun".to_string());
  }
  if let Some((module, after)) = python_module(argv) {
    if matches!(module, "torch.distributed.run" | "torch.distributed.launch") {
      return Some(format!("python -m {module}"));
    }
    if module == "pytest" && pytest_selects_gpu(after) {
      return Some("pytest -m gpu".to_string());
    }
    if let Some(launcher) = launchers.iter().find(|launcher| launcher.as_str() == module) {
      return Some(format!("launcher {launcher}"));
    }
  }
  if base_name(name) == "pytest" && pytest_selects_gpu(&argv[1..]) {
    return Some("pytest -m gpu".to_string());
  }
  launchers
    .iter()
    .find(|launcher| name == *launcher || name.ends_with(&format!("/{launcher}")))
    .map(|launcher| format!("launcher {launcher}"))
}

/// The interpreter a command runs directly: `python`, `python3`, `python3.x`, `uv` or `pytest`, including the `uv run`
/// stage whose peeled argv no longer shows it. Such a command needs `CUDA_VISIBLE_DEVICES` cleared explicitly.
pub fn direct_compute(invocation: &Invocation) -> Option<String> {
  let name = base_name(invocation.argv.first()?);
  if is_python(name) || matches!(name, "uv" | "pytest") {
    return Some(name.to_string());
  }
  invocation
    .stages
    .iter()
    .any(|stage| stage.len() >= 2 && base_name(&stage[0]) == "uv" && stage[1] == "run")
    .then(|| "uv".to_string())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::commands::scan_guard::command::{Invocation, unwrap};

  fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(String::from).collect()
  }

  fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
  }

  fn invocation(text: &str) -> Invocation {
    unwrap(&words(text)).expect("the words unwrap")
  }

  #[test]
  fn leading_assignments_and_keywords_are_read_before_the_command() {
    let found = invocation("if CUDA_VISIBLE_DEVICES= torchrun x");
    assert_eq!(found.argv, ["torchrun", "x"]);
    assert!(clears_gpus(&found.env));
  }

  #[test]
  fn an_empty_or_minus_one_value_clears_and_anything_else_selects() {
    assert_eq!(selected_gpus(&[("CUDA_VISIBLE_DEVICES".into(), String::new())]), None);
    assert_eq!(selected_gpus(&[("CUDA_VISIBLE_DEVICES".into(), "-1".into())]), None);
    assert_eq!(
      selected_gpus(&[("CUDA_VISIBLE_DEVICES".into(), "0,1".into())]).as_deref(),
      Some("CUDA_VISIBLE_DEVICES=0,1")
    );
    assert_eq!(
      selected_gpus(&[("CUDA_VISIBLE_DEVICES".into(), "$GPU".into())]).as_deref(),
      Some("CUDA_VISIBLE_DEVICES=$GPU")
    );
  }

  #[test]
  fn universal_and_configured_launchers_are_recognized_in_command_position() {
    let launchers = ["train.entry".to_string()];
    assert_eq!(
      gpu_launch(&words("torchrun --nproc_per_node=2 t.py"), &launchers).as_deref(),
      Some("torchrun")
    );
    assert_eq!(
      gpu_launch(&words("/venv/bin/torchrun t.py"), &launchers).as_deref(),
      Some("torchrun")
    );
    assert_eq!(
      gpu_launch(&words("python3 -m torch.distributed.run x"), &launchers).as_deref(),
      Some("python -m torch.distributed.run")
    );
    assert_eq!(
      gpu_launch(&words("python -m train.entry cfg"), &launchers).as_deref(),
      Some("launcher train.entry")
    );
    assert_eq!(
      gpu_launch(&words("train.entry cfg"), &launchers).as_deref(),
      Some("launcher train.entry")
    );
    assert_eq!(
      gpu_launch(&words("/opt/bin/train.entry"), &launchers).as_deref(),
      Some("launcher train.entry")
    );
  }

  #[test]
  fn pytest_gpu_marker_is_refused_and_a_negated_marker_passes() {
    assert!(gpu_launch(&words("pytest t.py -m gpu"), &[]).is_some());
    assert!(gpu_launch(&words("python -m pytest -m gpu"), &[]).is_some());
    assert!(gpu_launch(&words("pytest t.py -mgpu"), &[]).is_some());
    assert!(gpu_launch(&strings(&["pytest", "t.py", "-m", "gpu and slow"]), &[]).is_some());
    assert!(gpu_launch(&strings(&["pytest", "t.py", "-m", "not gpu"]), &[]).is_none());
    assert!(gpu_launch(&strings(&["pytest", "t.py", "-m", "not gpu and cpu"]), &[]).is_none());
    assert!(gpu_launch(&words("pytest t.py"), &[]).is_none());
  }

  #[test]
  fn bare_python_and_inline_code_are_not_launches() {
    assert!(gpu_launch(&words("python3 -c import_json"), &[]).is_none());
    assert!(gpu_launch(&words("python3 check.py"), &["check".to_string()]).is_none());
  }

  #[test]
  fn direct_compute_names_each_interpreter_form() {
    for text in [
      "python check.py",
      "python3 -c 'import json'",
      "/venv/bin/python3.11 run.py",
      "uv pip install x",
      "pytest tests/t.py",
      "uv run python check.py",
      "env FOO=1 uv run --with x pytest t.py",
    ] {
      assert!(direct_compute(&invocation(text)).is_some(), "{text}");
    }
    for text in
      ["nvidia-smi", "grep x y", "echo hi", "job-queue submit --command x", "train.entry c"]
    {
      assert!(direct_compute(&invocation(text)).is_none(), "{text}");
    }
  }
}
