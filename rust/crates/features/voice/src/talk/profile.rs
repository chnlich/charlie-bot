//! The person's voice profile: one file of numbers under the CharlieBot home, mode 600, made from the dictation
//! recordings the server keeps. Switching the gate off deletes it. The server makes no profile of anyone else.
//!
//! [`ProfileKeeper`] looks at the switch every [`TICK`]: with the gate on it makes the profile, and again at most once
//! a day when newer recordings exist; with the gate off it deletes the file.

use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::fsutil;
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use futures_util::future::BoxFuture;
use tokio::task::AbortHandle;

use super::speaker::{self, DIMENSIONS, Voice};
use super::trial_of;
use crate::audio::SAMPLE_RATE;
use crate::recordings::{RecordedWav, recorded_wavs};
use crate::resample::{resample_clip, s16_le_to_f32};
use crate::wav;

const FILE: &str = "talk_voice_profile.txt";
const TICK: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

const SECOND: usize = SAMPLE_RATE;
/// The newest recordings looked through.
const SCANNED: usize = 600;
/// The speech taken, and the least a profile is made of.
const TARGET: usize = 210 * SECOND;
const LEAST: usize = 120 * SECOND;
/// The most speech from one recording, from one day while other days can give it, and from one microphone's own turn.
const PER_RECORDING: usize = 30 * SECOND;
const PER_DAY: usize = 60 * SECOND;
const PER_MICROPHONE: usize = 30 * SECOND;
/// A recording with less speech gives no steady voice.
const LEAST_RECORDING: usize = 2 * SECOND;
/// The speech one embedding takes.
const PIECE: usize = 4 * SECOND;
/// A recording this unlike the others is left out: other people's recordings score under it.
const UNLIKE: f32 = 0.37;

pub(super) fn path(home: &Path) -> PathBuf {
  home.join(FILE)
}

/// The profile, or `None` when none is made.
pub(super) fn read(home: &Path) -> anyhow::Result<Option<Voice>> {
  let text = match std::fs::read_to_string(path(home)) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error.into()),
  };
  let numbers: Vec<f32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>()?;
  anyhow::ensure!(numbers.len() == DIMENSIONS, "the voice profile holds {} numbers", numbers.len());
  Ok(speaker::unit(numbers))
}

pub(super) fn write(home: &Path, voice: &[f32]) -> std::io::Result<()> {
  let text: String = voice.iter().map(|number| format!("{number}\n")).collect();
  fsutil::atomic_write_mode(&path(home), text.as_bytes(), 0o600)
}

fn delete(home: &Path) -> std::io::Result<()> {
  match std::fs::remove_file(path(home)) {
    Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
    _ => Ok(()),
  }
}

/// The speech of one recording, at the model's rate.
fn speech_of(recording: &Path) -> Option<Vec<f32>> {
  let body = std::fs::read(recording).ok()?;
  let data = wav::read(&body).ok()?;
  if data.sample_width != wav::SAMPLE_WIDTH || data.channels != wav::CHANNELS {
    return None;
  }
  let samples = s16_le_to_f32(data.frames).ok()?;
  let samples = resample_clip(&samples, data.frame_rate, speaker::RATE).ok()?;
  let mut speech = speaker::speech(&samples);
  speech.truncate(PER_RECORDING);
  Some(speech)
}

struct Taken {
  speech: Vec<f32>,
}

/// The speech a profile is made of, from `recordings`, newest first: a share for every named microphone, then the
/// newest of the other days, and more of the same days only when those are too few.
fn choose(recordings: &[RecordedWav], speech_of: impl Fn(&Path) -> Option<Vec<f32>>) -> Vec<Taken> {
  let microphones: BTreeSet<&str> =
    recordings.iter().filter_map(|r| r.microphone.as_deref()).collect();
  let share = PER_MICROPHONE.min(TARGET / microphones.len().max(1));
  let mut taken: Vec<Option<Taken>> = recordings.iter().map(|_| None).collect();
  let mut total = 0;
  let mut by_day: HashMap<&str, usize> = HashMap::new();
  let mut by_microphone: HashMap<&str, usize> = HashMap::new();
  // (only named microphones short of their share, only days short of theirs)
  for (microphone_turn, day_cap) in [(true, false), (false, true), (false, false)] {
    for (recording, slot) in recordings.iter().zip(&mut taken) {
      if !microphone_turn && total >= TARGET {
        break;
      }
      let microphone = recording.microphone.as_deref();
      let short = microphone.is_some_and(|m| by_microphone.get(m).is_none_or(|&n| n < share));
      let full = by_day.get(recording.day.as_str()).is_some_and(|&n| n >= PER_DAY);
      if slot.is_some() || (microphone_turn && !short) || (day_cap && full) {
        continue;
      }
      let Some(speech) = speech_of(&recording.path).filter(|s| s.len() >= LEAST_RECORDING) else {
        continue;
      };
      total += speech.len();
      *by_day.entry(recording.day.as_str()).or_default() += speech.len();
      if let Some(microphone) = microphone {
        *by_microphone.entry(microphone).or_default() += speech.len();
      }
      *slot = Some(Taken { speech });
    }
  }
  taken.into_iter().flatten().collect()
}

/// The sum of `voices`, each counted by its weight.
fn mean<'a>(voices: impl Iterator<Item = (&'a Voice, f32)>) -> Option<Voice> {
  let mut sum = vec![0.0; DIMENSIONS];
  for (voice, weight) in voices {
    sum.iter_mut().zip(voice).for_each(|(s, x)| *s += x * weight);
  }
  speaker::unit(sum)
}

/// One voice from the voices of several recordings, each with its seconds of speech, without those unlike the rest.
fn combine(voices: &[(Voice, usize)]) -> Option<Voice> {
  let alike: Vec<(&Voice, usize)> = voices
    .iter()
    .enumerate()
    .filter(|(i, (voice, _))| {
      let others = voices.iter().enumerate().filter(|(j, _)| j != i);
      mean(others.map(|(_, (v, n))| (v, *n as f32)))
        .is_some_and(|rest| speaker::similarity(voice, &rest) >= UNLIKE)
    })
    .map(|(_, (voice, length))| (voice, *length))
    .collect();
  if alike.iter().map(|(_, length)| length).sum::<usize>() < LEAST {
    return None;
  }
  mean(alike.into_iter().map(|(voice, length)| (voice, length as f32)))
}

/// Makes the profile from the server's recordings. Returns whether they hold enough speech for one.
fn make(cfg: &CharlieBotConfig) -> anyhow::Result<bool> {
  let model = speaker::model(&cfg.charliebot_home)?;
  let recordings = recorded_wavs(cfg, SCANNED)?;
  let mut voices = Vec::new();
  for taken in choose(&recordings, speech_of) {
    let pieces: Vec<Voice> = taken
      .speech
      .chunks(PIECE)
      .filter(|piece| piece.len() >= LEAST_RECORDING)
      .map(|piece| model.voice(piece))
      .collect::<anyhow::Result<_>>()?;
    if let Some(voice) = mean(pieces.iter().map(|piece| (piece, 1.0))) {
      voices.push((voice, taken.speech.len()));
    }
  }
  let Some(voice) = combine(&voices) else { return Ok(false) };
  write(&cfg.charliebot_home, &voice)?;
  Ok(true)
}

/// Whether the profile is to be made now: none is made, or it is a day old and a newer recording exists.
fn due(cfg: &CharlieBotConfig) -> anyhow::Result<bool> {
  let made = match std::fs::metadata(path(&cfg.charliebot_home)) {
    Ok(metadata) => metadata.modified()?,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
    Err(error) => return Err(error.into()),
  };
  if SystemTime::now().duration_since(made).unwrap_or_default() < DAY {
    return Ok(false);
  }
  let Some(newest) = recorded_wavs(cfg, 1)?.into_iter().next() else { return Ok(false) };
  Ok(std::fs::metadata(newest.path)?.modified()? > made)
}

/// One look at the switch. `tried` is when a profile was last made or failed to be.
fn keep(cfg: &CharlieBotConfig, tried: &mut Option<SystemTime>) -> anyhow::Result<()> {
  if !trial_of(cfg).is_some_and(|trial| trial.enable_speaker_gate) {
    *tried = None;
    delete(&cfg.charliebot_home)?;
    return Ok(());
  }
  // The load here is not waited for by any utterance.
  speaker::model(&cfg.charliebot_home)?;
  if tried.is_some_and(|at| at.elapsed().unwrap_or_default() < DAY) || !due(cfg)? {
    return Ok(());
  }
  *tried = Some(SystemTime::now());
  let made = make(cfg)?;
  tracing::info!(target: VOICE_LOG_TARGET, made, "talk_speaker_profile");
  Ok(())
}

#[derive(Default)]
pub(crate) struct ProfileKeeper {
  task: Mutex<Option<AbortHandle>>,
}

impl Service for ProfileKeeper {
  fn name(&self) -> &'static str {
    "voice_talk_speaker_profile"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let features = ctx.features.clone();
      let task = tokio::spawn(async move {
        let tried = Arc::new(Mutex::new(None));
        loop {
          let (features, tried) = (features.clone(), tried.clone());
          let look = tokio::task::spawn_blocking(move || {
            let cfg = features.config.get()?;
            keep(&cfg, &mut tried.lock().expect("the last attempt lock"))
          });
          match look.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
              tracing::warn!(target: VOICE_LOG_TARGET, error = %format!("{error:#}"), "talk_speaker_profile_failed");
            }
            Err(error) => {
              tracing::warn!(target: VOICE_LOG_TARGET, error = %error, "talk_speaker_profile_failed");
            }
          }
          tokio::time::sleep(TICK).await;
        }
      });
      *self.task.lock().expect("the profile task lock") = Some(task.abort_handle());
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      if let Some(task) = self.task.lock().expect("the profile task lock").take() {
        task.abort();
      }
      Ok(())
    })
  }
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;
  use std::os::unix::fs::PermissionsExt;

  use charliebot_services::RuntimeHooks;

  use super::*;

  fn voice(axis: usize) -> Voice {
    let mut numbers = vec![0.0; DIMENSIONS];
    numbers[axis] = 1.0;
    numbers
  }

  #[test]
  fn the_profile_file_is_owner_only_and_goes_away_with_the_switch() {
    let home = tempfile::tempdir().unwrap();
    write(home.path(), &voice(3)).unwrap();
    let mode = std::fs::metadata(path(home.path())).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(read(home.path()).unwrap(), Some(voice(3)));
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.voice", crate::entry::register_alone).unwrap();
    let cfg = registry.load_config(home.path()).unwrap();
    keep(&cfg, &mut None).unwrap();
    assert_eq!(read(home.path()).unwrap(), None);
  }

  #[test]
  fn a_recording_unlike_the_rest_stays_out_and_too_little_speech_makes_no_profile() {
    let minute = 60 * SECOND;
    let voices = [(voice(0), minute), (voice(0), minute), (voice(1), minute)];
    assert_eq!(combine(&voices), Some(voice(0)));
    assert_eq!(combine(&voices[..1]), None);
  }

  #[test]
  fn the_speech_chosen_takes_every_microphone_and_several_days() {
    let recording = |day: &str, microphone: Option<&str>, name: usize| RecordedWav {
      path: PathBuf::from(format!("{day}/{name}")),
      day: day.to_string(),
      microphone: microphone.map(str::to_string),
    };
    let mut recordings: Vec<RecordedWav> =
      (0..20).map(|i| recording("d3", Some("desk"), i)).collect();
    recordings.extend((0..20).map(|i| recording("d2", None, i)));
    recordings.push(recording("d1", Some("phone"), 0));
    let seen = RefCell::new(Vec::new());
    let taken = choose(&recordings, |path| {
      seen.borrow_mut().push(path.display().to_string());
      Some(vec![0.0; PER_RECORDING])
    });
    assert_eq!(taken.iter().map(|t| t.speech.len()).sum::<usize>(), TARGET);
    let seen = seen.into_inner();
    assert!(seen.contains(&"d1/0".to_string()) && seen.iter().any(|p| p.starts_with("d2/")));
  }
}
