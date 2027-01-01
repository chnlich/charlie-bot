//! The `--file` check of the session-scoped commands (`web reply`, `web status set`, `session send`): the file must be
//! a fresh, session-local input, not a stale scratch file.
//!
//! Two rules apply:
//!
//! - containment: the bounding session's directory exists on disk and the resolved path lies inside it, so the file is
//!   one that session's own runs could have written. Inside a run the bound session is the verified caller's own — a
//!   `web reply --session` may name another session, but the file still comes from this run's session; without a run
//!   token the bound session is the one the command names;
//! - freshness: when `CHARLIEBOT_RUN_TOKEN` verifies, the file's mtime is not before `started_at` rounded down to a
//!   whole second, so a file an earlier run left behind is refused. A run token that does not verify is an error: an
//!   unidentified caller is never let through.
//!
//! Linux may stamp file writes with `CLOCK_REALTIME_COARSE`, which can lag the `CLOCK_REALTIME` clock used for
//! `started_at` by several milliseconds. The comparison floors `started_at` to whole seconds so a file written during
//! the run passes while files from earlier seconds remain stale. A caller with no token — an operator at a shell —
//! gets the containment rule alone.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_core::utc_datetime::UtcDateTime;
use time::OffsetDateTime;

use crate::caller_identity::{self, CallerIdentity};

/// Check `file` for the command acting on `session_id` under profile home `home`; returns the resolved path to read.
/// `file` is a path, not `-` — callers skip stdin before calling.
pub fn check(file: &str, session_id: &str, home: &Path) -> Result<PathBuf, String> {
  let resolved = paths::realpath(Path::new(file));
  let caller = match std::env::var_os(RUN_TOKEN_ENV) {
    None => None,
    Some(token) => {
      let token = token.into_string().map_err(|_| format!("{RUN_TOKEN_ENV} is not valid UTF-8"))?;
      Some(caller_identity::verify(home, &token).map_err(|error| format!("{error:#}"))?)
    }
  };
  let bound = caller.as_ref().map_or(session_id, |caller| caller.claims.session_id.as_str());
  let session_dir = sessions_dir_in(home).join(bound);
  if !session_dir.is_dir() {
    return Err(format!(
      "the session directory {} does not exist: --file requires an existing session directory",
      session_dir.display()
    ));
  }
  let dir = paths::realpath(&session_dir);
  if !resolved.starts_with(&dir) {
    return Err(format!(
      "{file} is outside the session directory {}: --file takes a file inside the session's own directory. Write the \
       file in that directory, or pass `--file -` with the text on standard input",
      dir.display()
    ));
  }
  let Some(caller) = caller else {
    return Ok(resolved);
  };
  fresh(&resolved, file, &caller).map(|()| resolved)
}

/// The freshness rule: an existing file's mtime is not before the run's `started_at`. A file that does not exist yet
/// fails later, in the read itself; only an existing file's mtime is checked.
fn fresh(resolved: &Path, file: &str, caller: &CallerIdentity) -> Result<(), String> {
  let started = caller.run.started_at.ok_or_else(|| {
    format!("the current run has no started_at timestamp; refusing --file {file}")
  })?;
  let started_time = started.into_inner();
  let started_subsecond = Duration::from_nanos(u64::from(started_time.nanosecond()));
  let started_at = SystemTime::from(started_time);
  let started_floor = started_at - started_subsecond;
  let metadata = std::fs::metadata(resolved)
    .map_err(|error| format!("cannot read --file {file} metadata: {error}"))?;
  let mtime = metadata
    .modified()
    .map_err(|error| format!("cannot read --file {file} modification time: {error}"))?;
  if mtime < started_floor {
    return Err(format!(
      "{file} predates the current run (modified {}, run started {}): --file takes a file this run wrote",
      stamp(mtime),
      stamp(started_at)
    ));
  }
  Ok(())
}

fn stamp(time: SystemTime) -> String {
  UtcDateTime::from(OffsetDateTime::from(time)).to_str()
}

#[cfg(test)]
mod tests {
  use std::fs::File;
  use std::sync::{Mutex, MutexGuard};

  use serde_json::json;
  use tempfile::{Builder, TempDir};

  use super::*;
  use charliebot_core::run_token::{self, RunTokenClaims};

  static ENV_LOCK: Mutex<()> = Mutex::new(());

  /// Holds the env lock and restores `CHARLIEBOT_RUN_TOKEN` on drop, so the token tests never race.
  struct TokenEnv {
    _lock: MutexGuard<'static, ()>,
    previous: Option<String>,
  }

  impl TokenEnv {
    fn set(token: Option<&str>) -> Self {
      let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
      let previous = std::env::var(RUN_TOKEN_ENV).ok();
      unsafe {
        match token {
          Some(value) => std::env::set_var(RUN_TOKEN_ENV, value),
          None => std::env::remove_var(RUN_TOKEN_ENV),
        }
      }
      Self { _lock: lock, previous }
    }
  }

  impl Drop for TokenEnv {
    fn drop(&mut self) {
      unsafe {
        match &self.previous {
          Some(value) => std::env::set_var(RUN_TOKEN_ENV, value),
          None => std::env::remove_var(RUN_TOKEN_ENV),
        }
      }
    }
  }

  const SESSION: &str = "synthetic-session";
  const RUN: &str = "synthetic-run";

  /// A home whose `synthetic-session` has session metadata and one run record started at `started_at`.
  fn fixture(started_at: &str) -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let session_dir = home.path().join("sessions").join(SESSION);
    let run_dir = session_dir.join("data").join("runs").join(RUN);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .unwrap();
    std::fs::write(
      session_dir.join("metadata.json"),
      json!({"name": "synthetic", "profile": "worker"}).to_string(),
    )
    .unwrap();
    std::fs::write(
      run_dir.join("metadata.json"),
      json!({"id": RUN, "session_id": SESSION, "started_at": started_at}).to_string(),
    )
    .unwrap();
    (home, session_dir)
  }

  fn token_for(session_id: &str) -> String {
    run_token::sign_run_token(
      &RunTokenClaims {
        session_id: session_id.to_string(),
        run_id: RUN.to_string(),
        agent: "worker".to_string(),
      },
      "synthetic-key",
    )
    .unwrap()
  }

  /// Set `file`'s mtime to the instant `stamp` names; the freshness cases pin it instead of reading the clock.
  fn set_mtime(file: &Path, stamp: &str) {
    let mtime = SystemTime::from(UtcDateTime::parse(stamp).expect("a stamp parses").into_inner());
    File::options()
      .write(true)
      .open(file)
      .and_then(|handle| handle.set_modified(mtime))
      .expect("the file's mtime is set");
  }

  #[test]
  fn a_file_outside_the_session_directory_is_refused() {
    let (home, session_dir) = fixture("2020-01-01T00:00:00.000000Z");
    let _env = TokenEnv::set(None);
    let outside = home.path().join("elsewhere.txt");
    std::fs::write(&outside, "text").unwrap();
    let inside = session_dir.join("reply.txt");
    std::fs::write(&inside, "text").unwrap();
    let error = check(outside.to_str().unwrap(), SESSION, home.path()).unwrap_err();
    assert!(error.contains("outside the session directory"), "{error}");
    assert!(error.contains("`--file -`"), "the refusal names standard input: {error}");
    assert!(check(inside.to_str().unwrap(), SESSION, home.path()).is_ok());
  }

  #[test]
  fn a_tmpfs_file_outside_the_session_directory_is_refused() {
    let (home, _session_dir) = fixture("2020-01-01T00:00:00.000000Z");
    let tmp = Builder::new().prefix("session-input-").tempdir().unwrap();
    let file = tmp.path().join("reply.txt");
    std::fs::write(&file, "text").unwrap();
    let _env = TokenEnv::set(None);

    let error = check(file.to_str().unwrap(), SESSION, home.path()).unwrap_err();

    assert!(error.contains("outside the session directory"), "{error}");
  }

  #[test]
  fn a_missing_session_directory_is_refused() {
    let (home, _session_dir) = fixture("2020-01-01T00:00:00.000000Z");
    let _env = TokenEnv::set(None);
    let anywhere = home.path().join("elsewhere.txt");
    std::fs::write(&anywhere, "text").unwrap();
    let error = check(anywhere.to_str().unwrap(), "no-such-session", home.path()).unwrap_err();
    assert!(error.contains("session directory"), "{error}");
  }

  #[test]
  fn a_file_older_than_the_run_is_refused() {
    let (home, session_dir) = fixture("2026-01-01T00:00:01.500000Z");
    let _env = TokenEnv::set(Some(&token_for(SESSION)));
    let file = session_dir.join("reply.txt");
    std::fs::write(&file, "text").unwrap();
    set_mtime(&file, "2026-01-01T00:00:00.999999Z");
    let error = check(file.to_str().unwrap(), SESSION, home.path()).unwrap_err();
    assert!(error.contains("predates the current run"), "{error}");
  }

  #[test]
  fn a_file_the_run_wrote_passes() {
    // The run's start falls mid-second; a file the run wrote can carry the second's start as its mtime, which is
    // earlier than `started_at` and still the run's own.
    let (home, session_dir) = fixture("2026-01-01T00:00:01.500000Z");
    let _env = TokenEnv::set(Some(&token_for(SESSION)));
    let file = session_dir.join("reply.txt");
    std::fs::write(&file, "text").unwrap();
    set_mtime(&file, "2026-01-01T00:00:01Z");
    assert!(check(file.to_str().unwrap(), SESSION, home.path()).is_ok());
  }

  #[test]
  fn the_callers_session_bounds_the_file_not_the_named_one() {
    let (home, _session_dir) = fixture("2020-01-01T00:00:00.000000Z");
    let other_dir = home.path().join("sessions").join("other-session");
    std::fs::create_dir_all(&other_dir).unwrap();
    let file = other_dir.join("reply.txt");
    std::fs::write(&file, "text").unwrap();
    let _env = TokenEnv::set(Some(&token_for(SESSION)));
    // The command names `other-session`, whose directory holds the file, but the verified caller's session is
    // `synthetic-session`: the file is outside the bound directory either way the command names it.
    let error = check(file.to_str().unwrap(), "other-session", home.path()).unwrap_err();
    assert!(error.contains("outside the session directory"), "{error}");
    assert!(check(file.to_str().unwrap(), SESSION, home.path()).is_err());
  }

  #[test]
  fn a_token_that_does_not_verify_is_an_error() {
    let (home, _session_dir) = fixture("2020-01-01T00:00:00.000000Z");
    let _env = TokenEnv::set(Some("not-a-token"));
    let error = check("anywhere.txt", SESSION, home.path()).unwrap_err();
    assert!(error.contains("does not verify"), "{error}");
  }
}
