//! Release CLI commands used by the switch and server alert tests, including `screenshots sizes`, which the capture
//! stage of an older release's switch scripts reads when a test switches back to that release.
use std::ffi::OsString;
use std::process::exit;

use charliebot_agents::cli_host::LazyHost;
use charliebot_chat_threads::platforms::slack;
use charliebot_tasks::web_screenshots::window_sizes;
use serde::Serialize;

fn main() {
  let args: Vec<OsString> = std::env::args_os().skip(1).collect();
  match args.first().and_then(|argument| argument.to_str()) {
    Some("screenshots") if args[1..] == ["sizes"] => {
      let desktop =
        window_sizes().iter().find(|size| !size.touch).expect("the list names a desktop size");
      println!("{desktop}");
      exit(0);
    }
    Some("config") => config(&args[1..]),
    Some("slack") => slack(&args[1..]),
    // The pinned release e2fe661ea (tests/switch_server/cross_version.rs) needs this: its `scripts/live-capture.sh`
    // reads the window sizes from the release's own binary, and stops there when no commit it moved across has a View
    // line.
    Some("screenshots") if args.len() == 2 && args[1] == "sizes" => {
      println!("1920x955");
      exit(0);
    }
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
