//! The stand-in for a release's `charliebot` binary in the switch tests: it serves `switch-helper`, the
//! `screenshots` reads the switch's capture step makes, `backend run` for the post-capture live view check, and the
//! `slack` post of `scripts/server-down-alert.sh`.
//! `KNOWN_VIEW` lists the View line(s) (one per line) that `screenshots resolve` passes.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::exit;

use charliebot_agents::backend_run;
use charliebot_agents::call_resolve::RESOLVE_PATH;
use charliebot_agents::cli_host::LazyHost;
use charliebot_backends::drivers::charlie_code::TASK_FILE_NAME;
use charliebot_chat_threads::platforms::slack;
use charliebot_cli_common::client;
use charliebot_core::config::CONFIG_FILENAME;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_tasks::web_screenshots::window_sizes;
use serde::Serialize;
use serde_json::json;

fn main() {
  let args: Vec<OsString> = std::env::args_os().skip(1).collect();
  match args.first().and_then(|argument| argument.to_str()) {
    Some("screenshots") => screenshots(&args[1..]),
    Some("backend") => backend(&args[1..]),
    Some("config") => config(&args[1..]),
    Some("slack") => slack(&args[1..]),
    Some(sub) if sub == charliebot_cli::commands::switch_helper::SUBCOMMAND => {}
    _ => {
      eprintln!("charliebot: unknown subcommand");
      exit(2);
    }
  }
  match charliebot_cli::commands::switch_helper::main(&args[1..]) {
    Ok(()) => exit(0),
    Err(failure) => exit_with_failure(&failure.body, failure.code),
  }
}

fn exit_with_failure<T: Serialize>(body: &T, code: i32) -> ! {
  match serde_json::to_string(body) {
    Ok(text) => eprintln!("{text}"),
    Err(error) => eprintln!("cannot render the failure: {error}"),
  }
  exit(code)
}

/// `config get KEY` runs the release CLI's own `config` command. The switch's caller check reads the server address
/// through it, so the command is the same one an operator runs.
fn config(args: &[OsString]) -> ! {
  match charliebot_cli::commands::config::main(args) {
    Ok(()) => exit(0),
    Err(failure) => exit_with_failure(&failure.body, failure.code),
  }
}

/// `slack ...` runs the release CLI's own `slack` command, whose reads of the profile home
/// `scripts/server-down-alert.sh` depends on when the config does not parse.
fn slack(args: &[OsString]) -> ! {
  match slack::cli::main(args, &LazyHost::new(charliebot_cli::host::compose)) {
    Ok(()) => exit(0),
    Err(failure) => exit_with_failure(&failure.body, failure.code),
  }
}

/// `sizes` prints `FAKE_SCREENSHOT_SIZES` (one per line) or the list's first desktop size. `resolve VIEW` takes a View
/// line and passes only the values listed in `KNOWN_VIEW` (one per line), and refuses any other with the shape the real
/// CLI prints.
fn screenshots(args: &[OsString]) -> ! {
  let args: Option<Vec<&str>> = args.iter().map(|argument| argument.to_str()).collect();
  let code = match args.as_deref() {
    Some(["sizes"]) => {
      if let Ok(sizes) = std::env::var("FAKE_SCREENSHOT_SIZES") {
        for size in sizes.split_whitespace() {
          println!("{size}");
        }
      } else {
        let desktop =
          window_sizes().iter().find(|size| !size.touch).expect("the list names a desktop size");
        println!("{desktop}");
      }
      0
    }
    Some(["resolve", view])
      if std::env::var("KNOWN_VIEW").is_ok_and(|known| {
        known.lines().any(|line| line == view.split_once(": ").map_or(*view, |(_, url)| url))
      }) =>
    {
      0
    }
    Some(["resolve", view]) => {
      eprintln!(
        "the View line `{view}` must name a view on the live server, but the live server does not know it"
      );
      1
    }
    _ => {
      eprintln!("charliebot: unknown screenshots command");
      2
    }
  };
  exit(code)
}

/// `backend resolve --call <class>`: asks the server for the call's option with the caller's credential, as the real
/// `backend resolve` does, so a refused run token fails here with the server's detail.
fn backend_resolve(args: &[&str]) -> ! {
  let Some(call) = flag_value(args, "--call") else {
    eprintln!("charliebot backend resolve: expected --call");
    exit(2);
  };
  match client::post(RESOLVE_PATH, json!({ "call": call }), None, &[]) {
    Ok(resolved) => {
      println!("{resolved}");
      exit(0);
    }
    Err(failure) => {
      eprintln!("{}", serde_json::to_string(&failure.body).expect("a JSON body"));
      exit(failure.code);
    }
  }
}

/// `backend run --call <class> --task-file <path>`: refuses `--one-shot`, checks `backends.calls.judge` in
/// `$CHARLIEBOT_HOME/config.yaml` when `FAKE_JUDGE_CHECK_CONFIG=1`, records invocation state when
/// `FAKE_JUDGE_RECORD_DIR` is set, writes `events.ndjson` in the current directory, and returns the configured answer
/// or failure.
fn backend(args: &[OsString]) -> ! {
  let args: Option<Vec<&str>> = args.iter().map(|argument| argument.to_str()).collect();
  let Some(args) = args else {
    eprintln!("charliebot backend: non-UTF-8 arguments");
    exit(2);
  };
  if args.first().copied() == Some("resolve") {
    backend_resolve(&args[1..]);
  }
  if args.first().copied() != Some("run") {
    eprintln!("charliebot: unknown backend command");
    exit(2);
  }
  if args.contains(&"--one-shot") {
    eprintln!("charliebot backend run: --one-shot is forbidden for live view check");
    exit(2);
  }
  let call = flag_value(&args[1..], "--call");
  let task_file = flag_value(&args[1..], "--task-file");
  if call.is_none() || task_file.is_none() {
    eprintln!("charliebot backend run: expected --call and --task-file");
    exit(2);
  }
  let task_file = task_file.expect("checked");
  let task_text = fs::read_to_string(task_file).unwrap_or_else(|error| {
    eprintln!("charliebot backend run: cannot read {task_file}: {error}");
    exit(1);
  });

  // The option comes from the server, asked the way the real `backend run` asks: the client picks the caller's
  // credential from the environment, so a refused run token fails the call here as it does there.
  let call = call.expect("checked");
  if let Err(failure) = client::post(RESOLVE_PATH, json!({ "call": call }), None, &[]) {
    eprintln!("{}", serde_json::to_string(&failure.body).expect("a JSON body"));
    exit(failure.code);
  }

  if std::env::var("FAKE_JUDGE_CHECK_CONFIG").ok().as_deref() == Some("1") {
    let home = std::env::var(CHARLIEBOT_HOME_ENV).unwrap_or_default();
    let cfg_path = Path::new(&home).join(CONFIG_FILENAME);
    let cfg_text = fs::read_to_string(&cfg_path).unwrap_or_default();
    if !cfg_text.lines().any(|line| line.trim_start().starts_with("judge:")) {
      eprintln!(
        "{{\"error\":\"backends.calls.judge is unset; \
         name a backends.options or backends.pools id for it in config.yaml\"}}"
      );
      exit(1);
    }
  }

  let cwd = std::env::current_dir().expect("cwd");
  if let Ok(record_dir) = std::env::var("FAKE_JUDGE_RECORD_DIR") {
    let record_dir = Path::new(&record_dir);
    fs::create_dir_all(record_dir).expect("record dir");
    fs::write(record_dir.join("args.txt"), args.join("\n")).expect("args.txt");
    fs::write(record_dir.join("cwd.txt"), cwd.display().to_string()).expect("cwd.txt");
    fs::write(record_dir.join(TASK_FILE_NAME), &task_text).expect("record the task file copy");
    let mut entries: Vec<String> = fs::read_dir(&cwd)
      .expect("read cwd")
      .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
      .collect();
    entries.sort();
    fs::write(record_dir.join("cwd_entries.txt"), entries.join("\n")).expect("cwd_entries.txt");
  }

  fs::write(
    cwd.join(backend_run::RAW_EVENTS_FILE_NAME),
    "{\"type\":\"result\",\"result\":\"recorded\"}\n",
  )
  .expect("write the raw event stream");

  if let Ok(stderr) = std::env::var("FAKE_JUDGE_STDERR") {
    eprintln!("{stderr}");
  }
  if let Ok(code_str) = std::env::var("FAKE_JUDGE_EXIT_CODE")
    && let Ok(code) = code_str.parse::<i32>()
    && code != 0
  {
    exit(code);
  }
  if let Ok(stdout) = std::env::var("FAKE_JUDGE_STDOUT") {
    print!("{stdout}");
  }
  exit(0)
}

fn flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
  args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1])
}
