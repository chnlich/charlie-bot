//! Reads one simple command for the ssh GPU guard: the environment it sets, the command it runs after its wrappers, and
//! whether that command launches GPU work.

use charliebot_core::systemd::RUN_BINARY;

/// The reserved words that can stand before a command word. They are skipped, not read as a command name.
pub(super) const KEYWORDS: &[&str] =
  &["!", "{", "}", "do", "done", "elif", "else", "fi", "if", "then", "until", "while"];

/// The shells whose `-c` argument, or stdin, is a command text.
pub const SHELLS: &[&str] = &["bash", "dash", "ksh", "sh", "zsh"];

/// The options of `uv run` that take a separate argument.
const UV_RUN_ARG_OPTIONS: &[&str] = &[
  "--with",
  "--python",
  "-p",
  "--directory",
  "--project",
  "--env-file",
  "--extra",
  "--group",
  "--package",
  "--index",
  "--index-url",
  "--extra-index-url",
  "--find-links",
  "-f",
  "--cache-dir",
  "--color",
  "--config-file",
  "--resolution",
  "--exclude-newer",
  "--only-group",
  "--no-group",
  "--refresh-package",
  "--upgrade-package",
  "--python-platform",
  "--link-mode",
  "--index-strategy",
  "--keyring-provider",
  "--reinstall-package",
  "--no-binary-package",
  "--no-build-package",
  "-C",
  "--config-setting",
];

/// The options of `sudo` that take a separate argument.
const SUDO_ARG_OPTIONS: &[&str] = &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "-U", "--user", "--group"];

/// The long options of `systemd-run` that take a separate argument when written without `=`.
const SYSTEMD_RUN_LONG_ARG_OPTIONS: &[&str] = &[
  "--description",
  "--unit",
  "--slice",
  "--property",
  "--working-directory",
  "--uid",
  "--gid",
  "--nice",
  "--machine",
  "--host",
  "--service-type",
  "--timer-property",
  "--path-property",
  "--socket-property",
  "--on-active",
  "--on-boot",
  "--on-startup",
  "--on-unit-active",
  "--on-unit-inactive",
  "--on-calendar",
  "--on-clock-change",
  "--on-timezone",
  "--timer",
];

/// The short options of `systemd-run` that take an argument. `-E` sets an environment variable.
const SYSTEMD_RUN_SHORT_ARG_OPTIONS: &[char] = &['d', 'u', 's', 'p', 'E', 'M', 'H'];

/// The `xargs` options that take a separate argument.
const XARGS_ARG_OPTIONS: &[&str] = &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"];

/// The variable that selects the GPUs a process sees.
pub const CUDA_VISIBLE_DEVICES: &str = "CUDA_VISIBLE_DEVICES";

/// One command after its wrappers: the environment it runs with, and its command word and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
  pub env: Vec<(String, String)>,
  pub argv: Vec<String>,
}

/// Reads one simple command's words. Leading assignments and each wrapper's assignments make up its environment, and
/// each wrapper is removed so that the command it runs is `argv[0]`.
pub fn unwrap(words: &[String]) -> Result<Invocation, String> {
  let mut env = Vec::new();
  let mut rest = words.to_vec();
  loop {
    let mut start = 0;
    while let Some(word) = rest.get(start) {
      if let Some(assignment) = assignment(word) {
        env.push(assignment);
      } else if !KEYWORDS.contains(&word.as_str()) {
        break;
      }
      start += 1;
    }
    rest.drain(..start);
    let Some(name) = rest.first().map(|word| base_name(word).to_string()) else {
      return Ok(Invocation { env, argv: Vec::new() });
    };
    match unwrap_wrapper(&name, &rest[1..], &mut env)? {
      Some(next) => rest = next,
      None => return Ok(Invocation { env, argv: rest }),
    }
  }
}

/// The words left after a wrapper and its options, or `None` when `name` is not a wrapper.
fn unwrap_wrapper(name: &str, args: &[String], env: &mut Vec<(String, String)>) -> Result<Option<Vec<String>>, String> {
  let rest: Vec<String> = match name {
    "builtin" | "nohup" | "setsid" => from(skip_options(args, &[]), 0),
    "exec" => from(skip_options(args, &["-a"]), 0),
    "time" => from(skip_options(args, &["-f", "-o"]), 0),
    "nice" => from(skip_options(args, &["-n", "--adjustment"]), 0),
    "ionice" => from(skip_options(args, &["-c", "-n", "-p", "-P", "-u"]), 0),
    "stdbuf" => from(skip_options(args, &["-i", "-o", "-e"]), 0),
    "xargs" => from(skip_options(args, XARGS_ARG_OPTIONS), 0),
    "sudo" => from(skip_options(args, SUDO_ARG_OPTIONS), 0),
    "timeout" => from(skip_options(args, &["-k", "-s", "--kill-after", "--signal"]), 1),
    "command" => {
      if leading_flags(args).any(|flag| flag.contains('v') || flag.contains('V')) {
        return Ok(Some(Vec::new()));
      }
      from(skip_options(args, &[]), 0)
    }
    "taskset" => {
      // `-p` takes a mask and a process id, and runs no command.
      if leading_flags(args).any(|flag| flag.contains('p')) {
        return Ok(Some(Vec::new()));
      }
      from(skip_options(args, &[]), 1)
    }
    "uv" if args.first().is_some_and(|word| word == "run") => from(skip_options(&args[1..], UV_RUN_ARG_OPTIONS), 0),
    "env" => return env_wrapper(args, env).map(Some),
    name if name == RUN_BINARY => return systemd_run(args, env).map(Some),
    _ => return Ok(None),
  };
  Ok(Some(rest))
}

/// `env [-i] [-u NAME] [-C DIR] [-S STRING] [NAME=VALUE]... [COMMAND ARG...]`. `-S` splits its string into words.
fn env_wrapper(args: &[String], env: &mut Vec<(String, String)>) -> Result<Vec<String>, String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    match arg.as_str() {
      "--" => {
        index += 1;
        break;
      }
      "-i" | "-0" | "-v" | "--ignore-environment" | "--null" | "--debug" => index += 1,
      "-u" | "-C" | "--unset" | "--chdir" => index += 2,
      "-S" | "--split-string" => {
        let text = args.get(index + 1).ok_or("env -S takes a string")?;
        return Ok(split_string(text, &args[index + 2..]));
      }
      _ if arg.starts_with("--split-string=") => {
        return Ok(split_string(&arg["--split-string=".len()..], &args[index + 1..]));
      }
      _ if arg.starts_with("-S") => return Ok(split_string(&arg[2..], &args[index + 1..])),
      _ if arg.starts_with("--unset=") || arg.starts_with("--chdir=") => index += 1,
      _ if arg.starts_with("-u") || arg.starts_with("-C") => index += 1,
      _ if arg.starts_with('-') && arg != "-" => index += 1,
      _ => match assignment(arg) {
        Some(assignment) => {
          env.push(assignment);
          index += 1;
        }
        None => break,
      },
    }
  }
  Ok(from(args, index))
}

fn split_string(text: &str, tail: &[String]) -> Vec<String> {
  text.split_whitespace().map(String::from).chain(tail.iter().cloned()).collect()
}

/// `systemd-run [OPTION]... COMMAND ARG...`. `--setenv` and `-E` set the environment of the command.
fn systemd_run(args: &[String], env: &mut Vec<(String, String)>) -> Result<Vec<String>, String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if let Some(long) = arg.strip_prefix("--") {
      let (name, inline) = match long.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (long, None),
      };
      if name == "setenv" {
        let value = match inline {
          Some(value) => {
            index += 1;
            value
          }
          None => {
            index += 2;
            args.get(index - 1).ok_or("systemd-run --setenv takes a value")?.clone()
          }
        };
        env.extend(assignment(&value));
      } else if inline.is_none() && SYSTEMD_RUN_LONG_ARG_OPTIONS.contains(&format!("--{name}").as_str()) {
        index += 2;
      } else {
        index += 1;
      }
    } else if arg.starts_with('-') && arg.len() > 1 {
      let flags: Vec<char> = arg[1..].chars().collect();
      let mut consumed_next = false;
      if let Some(at) = flags.iter().position(|flag| SYSTEMD_RUN_SHORT_ARG_OPTIONS.contains(flag)) {
        let attached: String = flags[at + 1..].iter().collect();
        let value = if attached.is_empty() {
          consumed_next = true;
          args.get(index + 1).ok_or("systemd-run takes a value for an option")?.clone()
        } else {
          attached
        };
        if flags[at] == 'E' {
          env.extend(assignment(&value));
        }
      }
      index += if consumed_next { 2 } else { 1 };
    } else {
      break;
    }
  }
  Ok(from(args, index))
}

/// The options of a command, skipped with the arguments that the listed options take. Each option word is one word, so
/// an attached argument such as `-n19` needs no entry.
fn skip_options<'a>(args: &'a [String], arg_options: &[&str]) -> &'a [String] {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if !arg.starts_with('-') || arg == "-" {
      break;
    }
    index += if arg_options.contains(&arg.as_str()) { 2 } else { 1 };
  }
  args.get(index..).unwrap_or(&[])
}

fn leading_flags(args: &[String]) -> impl Iterator<Item = &String> {
  args.iter().take_while(|arg| arg.starts_with('-') && arg.as_str() != "-" && arg.as_str() != "--")
}

/// The words of `args` from `skip` on, copied.
fn from(args: &[String], skip: usize) -> Vec<String> {
  args.get(skip..).unwrap_or(&[]).to_vec()
}

/// A word that sets a variable: a name, then `=`, then the value. The value keeps any text after its `=`.
pub fn assignment(word: &str) -> Option<(String, String)> {
  let (name, value) = word.split_once('=')?;
  let mut chars = name.chars();
  let valid = chars.next().is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
    && chars.all(|character| character == '_' || character.is_ascii_alphanumeric());
  valid.then(|| (name.to_string(), value.to_string()))
}

/// The name of a command word without its directory.
pub fn base_name(word: &str) -> &str {
  word.rsplit_once('/').map_or(word, |(_, name)| name)
}

/// The shell text a command runs: the argument of a shell's `-c`, or the words of `eval`.
pub fn nested_text(argv: &[String]) -> Option<String> {
  let name = base_name(argv.first()?);
  if name == "eval" {
    return Some(argv[1..].join(" "));
  }
  if !SHELLS.contains(&name) {
    return None;
  }
  let flag = argv.iter().skip(1).position(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))?;
  argv.get(flag + 2).cloned()
}

/// Whether a command word runs a Python interpreter, such as `python` or `python3.11`.
fn is_python(name: &str) -> bool {
  name.strip_prefix("python").is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// The module that `python -m` runs, with the arguments after it. A `-c` text or a script path runs no module.
fn python_module(argv: &[String]) -> Option<(&str, &[String])> {
  if !is_python(base_name(argv.first()?)) {
    return None;
  }
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if arg == "-m" {
      let module = argv.get(index + 1)?;
      return Some((module.as_str(), argv.get(index + 2..).unwrap_or(&[])));
    }
    if let Some(module) = arg.strip_prefix("-m").filter(|_| !arg.starts_with("--")) {
      return Some((module, argv.get(index + 1..).unwrap_or(&[])));
    }
    if arg == "-c" {
      return None;
    }
    index += if arg == "-W" || arg == "-X" { 2 } else { 1 };
    if !arg.starts_with('-') {
      return None;
    }
  }
  None
}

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
  for token in expression.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|t| !t.is_empty()) {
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

/// The assignments that `export`, `declare` and their kin set in a command: their `NAME=VALUE` arguments.
pub fn export_assignments(argv: &[String]) -> Vec<(String, String)> {
  match argv.first().map(String::as_str) {
    Some("export" | "declare" | "typeset" | "local" | "readonly") => {
      argv.iter().skip(1).filter_map(|arg| assignment(arg)).collect()
    }
    _ => Vec::new(),
  }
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

#[cfg(test)]
mod tests {
  use super::*;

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
  fn wrappers_pass_their_environment_to_the_command_they_run() {
    let found = invocation(
      "nohup taskset -c 0-3 nice -n 19 env CUDA_VISIBLE_DEVICES=0 PYTHONDONTWRITEBYTECODE=1 /venv/bin/python -I cal.py",
    );
    assert_eq!(found.argv, ["/venv/bin/python", "-I", "cal.py"]);
    assert_eq!(
      found.env,
      [("CUDA_VISIBLE_DEVICES".to_string(), "0".to_string()), ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string())]
    );
  }

  #[test]
  fn timeout_skips_its_duration_and_systemd_run_reads_its_setenv() {
    assert_eq!(invocation("timeout 60 ssh -o BatchMode=yes h x").argv, ["ssh", "-o", "BatchMode=yes", "h", "x"]);
    let found =
      invocation("systemd-run --user --scope -q -p MemoryHigh=40G --setenv CUDA_VISIBLE_DEVICES=GPU-abc bash -c x");
    assert_eq!(found.argv, ["bash", "-c", "x"]);
    assert_eq!(found.env, [("CUDA_VISIBLE_DEVICES".to_string(), "GPU-abc".to_string())]);
    assert_eq!(invocation("systemd-run --user --setenv=CUDA_VISIBLE_DEVICES=0 bash").env[0].1, "0");
  }

  #[test]
  fn env_s_splits_its_string_into_words() {
    let found = invocation("env -S CUDA_VISIBLE_DEVICES=0 python x.py");
    assert_eq!(found.argv, ["python", "x.py"]);
    assert_eq!(found.env[0].1, "0");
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
  fn export_assignments_are_the_assignment_arguments_of_export() {
    let argv = words("export CUDA_VISIBLE_DEVICES=0,1");
    assert_eq!(export_assignments(&argv), [("CUDA_VISIBLE_DEVICES".to_string(), "0,1".to_string())]);
    assert!(export_assignments(&words("grep CUDA_VISIBLE_DEVICES=0 run.log")).is_empty());
  }

  #[test]
  fn universal_and_configured_launchers_are_recognized_in_command_position() {
    let launchers = ["train.entry".to_string()];
    assert_eq!(gpu_launch(&words("torchrun --nproc_per_node=2 t.py"), &launchers).as_deref(), Some("torchrun"));
    assert_eq!(gpu_launch(&words("/venv/bin/torchrun t.py"), &launchers).as_deref(), Some("torchrun"));
    assert_eq!(
      gpu_launch(&words("python3 -m torch.distributed.run x"), &launchers).as_deref(),
      Some("python -m torch.distributed.run")
    );
    assert_eq!(gpu_launch(&words("python -m train.entry cfg"), &launchers).as_deref(), Some("launcher train.entry"));
    assert_eq!(gpu_launch(&words("train.entry cfg"), &launchers).as_deref(), Some("launcher train.entry"));
    assert_eq!(gpu_launch(&words("/opt/bin/train.entry"), &launchers).as_deref(), Some("launcher train.entry"));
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
  fn nested_text_reads_a_shell_c_argument_and_eval() {
    assert_eq!(nested_text(&words("bash -lc run now")).as_deref(), Some("run"));
    assert_eq!(nested_text(&words("/bin/sh -c x")).as_deref(), Some("x"));
    assert_eq!(nested_text(&words("eval a b")).as_deref(), Some("a b"));
    assert!(nested_text(&words("bash -s")).is_none());
  }
}
