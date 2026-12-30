//! `charliebot secret run`: start a program with stored secrets in its environment, so a caller names a secret and
//! never holds its value. A name is `section.key` of `credentials.yaml`, or `PATH#ENTRY` of a listed secret file as
//! its mask text writes it (`charliebot_core::secret_mask`). The program takes this process over, so its streams,
//! signals and exit status are its own, and the caller's `foreground-call` masks its output.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::credentials::{Credentials, load_credentials};
use charliebot_core::home;
use charliebot_core::paths::expanduser;
use charliebot_core::secret_mask::{FileSecret, SecretMask, load_listed};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

#[derive(Parser)]
#[command(name = "secret", about = "Use a stored secret by its name")]
struct SecretCli {
  #[command(subcommand)]
  verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
  /// Run a program with secrets in its environment
  Run {
    /// An environment variable and the name of the secret it takes: `section.key` of credentials.yaml, or `PATH#ENTRY`
    /// of a listed secret file
    #[arg(long = "env", value_name = "NAME=SECRET", required = true)]
    env: Vec<String>,
    /// The program and its arguments
    #[arg(last = true, required = true, value_name = "PROGRAM")]
    command: Vec<OsString>,
  },
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let command = with_infer_long_args(SecretCli::command());
  let argv = std::iter::once(OsString::from("charliebot secret")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli =
    SecretCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  let Verb::Run { env, command } = cli.verb;
  let home = home::charliebot_home_dir()
    .map_err(|error| CliExit::usage(format!("could not resolve the CharlieBot home: {error}")))?;
  let values = resolve(&home, &env)?;
  let (program, arguments) = command.split_first().expect("clap requires the program");
  let error = Command::new(program).args(arguments).envs(values).exec();
  let mut failure = CliExit::error(format!("cannot run {}: {error}", Path::new(program).display()));
  failure.code = if error.kind() == ErrorKind::NotFound { 127 } else { 126 };
  Err(failure)
}

/// The variables to set, each with its secret's value. Every name resolves before the program starts.
fn resolve(home: &Path, env: &[String]) -> Result<Vec<(String, String)>, CliExit> {
  let listed = load_listed(home);
  for fault in &listed.faults {
    eprintln!("secret run: {fault}");
  }
  let credentials = load_credentials(home);
  env
    .iter()
    .map(|pair| {
      // The text is not echoed: a caller may have put a value where a name belongs.
      let (variable, name) = pair
        .split_once('=')
        .filter(|(variable, _)| !variable.is_empty())
        .ok_or_else(|| CliExit::usage("--env takes NAME=SECRET"))?;
      let value = if name.contains('#') {
        file_value(&listed.secrets, name)
      } else {
        let credentials = credentials.as_ref().map_err(|_| {
          CliExit::error(format!(
            "cannot read credentials.yaml of the CharlieBot home {}",
            home.display()
          ))
        })?;
        stored_value(credentials, name)?
      };
      let value =
        value.ok_or_else(|| unknown(home, name, credentials.as_ref().ok(), &listed.secrets))?;
      Ok((variable.to_string(), value))
    })
    .collect()
}

/// The value of `section.key` in `credentials.yaml`, or `None` when the file has no such entry.
fn stored_value(credentials: &Credentials, name: &str) -> Result<Option<String>, CliExit> {
  let Some((section, key)) = name.split_once('.') else {
    return Ok(None);
  };
  match credentials.get(section, key) {
    Ok(value) => Ok(value.map(|value| value.value_str())),
    Err(unreadable) => Err(CliExit::error(unreadable.to_string())),
  }
}

/// The value of `PATH#ENTRY`. A shell may expand the `~` of a name, so both sides compare expanded. The last entry of
/// a name wins, as the last assignment of an env file does.
fn file_value(secrets: &[FileSecret], name: &str) -> Option<String> {
  let wanted = expanduser(name);
  secrets
    .iter()
    .rev()
    .find(|secret| expanduser(&secret.name) == wanted)
    .map(|secret| secret.value.clone())
}

/// The refusal of a name that no source holds, after the known names on stderr.
fn unknown(
  home: &Path,
  name: &str,
  credentials: Option<&Credentials>,
  secrets: &[FileSecret],
) -> CliExit {
  let mut known: Vec<String> = credentials
    .iter()
    .flat_map(|credentials| {
      let readable = credentials.text_entries().map(|(section, key, _)| format!("{section}.{key}"));
      readable
        .chain(credentials.unreadable().map(|entry| format!("{}.{}", entry.section, entry.key)))
    })
    .chain(secrets.iter().map(|secret| secret.name.clone()))
    .collect();
  known.sort();
  known.dedup();
  eprintln!("known secret names:");
  for known in &known {
    eprintln!("  {known}");
  }
  let (mask, _) = SecretMask::load_partial(home);
  let name = mask.mask_str(name).unwrap_or_else(|| name.to_string());
  CliExit::error(format!("unknown secret name {name}"))
}
