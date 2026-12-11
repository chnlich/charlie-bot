//! Seeds the voice recordings of the serve shape: the runs that the voice feature stores under a session's `voice/`
//! directory (`features/voice/src/recordings.rs`). A run is one stem, `<UTC stamp>_<run id>`, with the WAV that the
//! upload or the relay stored, its transcript beside it and the `.json` parts that name the run's audio, startup and
//! failure. The audio is a synthetic tone and the transcript a phrase of the synthetic pool, so the home carries no
//! real audio, transcript or person data.
//!
//! The recordings draw from a stream of their own, seeded from the home's seed, so the sessions keep the bytes they had
//! before the recordings were seeded. Only the serve shape seeds them; the other shapes write none.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use charliebot_cli_common::fields::CLIENT_TS;
use charliebot_core::event_types;
use charliebot_voice::DEVICE_CAPTURE_SETTINGS_FIELD;
use chrono::{NaiveDateTime, TimeDelta};
use serde_json::{Value, json};

use crate::rng::Rng;
use crate::text;
use crate::{Language, Shape};

/// The sessions that hold recordings: the first `HOSTS` eligible sessions of the plan.
const HOSTS: usize = 3;
/// The runs of each host, in the order the hosts take them: the first host holds a relay run and an upload, the second
/// a relay run, and the third an upload that failed.
const HOST_RUNS: [&[(Source, Outcome)]; HOSTS] = [
  &[(Source::Relay, Outcome::Transcript), (Source::Upload, Outcome::Transcript)],
  &[(Source::Relay, Outcome::Transcript)],
  &[(Source::Upload, Outcome::UploadFailure)],
];
/// The sample rate of a recording: the rate the browser captures at and the rate of the WAV the voice feature stores.
const SAMPLE_RATE: u64 = 16_000;
/// The samples of one relay frame, and the time between two frame arrivals at that rate.
const CHUNK_SAMPLES: u64 = 2_048;
const CHUNK_MS: u64 = CHUNK_SAMPLES * 1_000 / SAMPLE_RATE;
/// The time of the relay's first frame arrival after the click, in milliseconds.
const FIRST_CHUNK_MS: u64 = 400;
/// The seed mix of the recordings' stream, so the stream differs from the home's own.
const STREAM_SALT: u64 = 0x766f_6963_652d_7265;
/// A host's recordings fall inside its span, so a host must have held a session at least this many minutes.
const MIN_HOST_SPAN_MINUTES: i64 = 120;
/// The voice backend that transcribed each recording.
const BACKEND: &str = "mock-voice";
/// The browser's capture facts at the click, which the voice feature stores under `audio.devices`.
const INPUT_DEVICE: &str = "Synthetic Laptop Microphone";
const OUTPUT_DEVICE: &str = "Synthetic Laptop Speakers";
/// The failure that the upload recorded for its run.
const UPLOAD_FAILURE: &str = "synthetic failure: the transcription backend closed the upload before a final event";

/// Where a run's WAV came from: the browser's upload, or the live relay with its startup report.
#[derive(Clone, Copy)]
enum Source {
  Upload,
  Relay,
}

/// How a run ended: with a transcript, or with the failure its upload recorded.
#[derive(Clone, Copy)]
enum Outcome {
  Transcript,
  UploadFailure,
}

/// The planned facts of one session that its recordings read.
pub(crate) struct Host {
  /// Whether the session is a manager.
  pub(crate) manager: bool,
  /// The session's seeded runs. A host takes recordings only when it holds a run that its row can link to.
  pub(crate) runs: usize,
  pub(crate) started_at: NaiveDateTime,
  pub(crate) modified_at: NaiveDateTime,
}

/// One seeded run: its stem, its samples, its `.json` parts and the transcript that the feature keeps beside them.
pub(crate) struct Recording {
  stem: String,
  samples: Vec<i16>,
  parts: Value,
  transcript: Option<String>,
}

/// The recordings of each planned session, by plan index. The serve shape gives the first `HOSTS` eligible sessions
/// their runs, and the other shapes give every session none.
pub(crate) fn plan(shape: Shape, hosts: &[Host], seed: u64, language: Language) -> Result<Vec<Vec<Recording>>> {
  let mut recordings: Vec<Vec<Recording>> = hosts.iter().map(|_| Vec::new()).collect();
  if shape != Shape::ServeTaskTree {
    return Ok(recordings);
  }
  let eligible: Vec<usize> =
    hosts.iter().enumerate().filter(|(_, host)| is_eligible(host)).map(|(index, _)| index).take(HOSTS).collect();
  if eligible.len() < HOSTS {
    bail!(
      "this home holds {} sessions with a run and {MIN_HOST_SPAN_MINUTES} minutes of span for voice recordings, \
       which needs {HOSTS}; generate the shared home at a larger count",
      eligible.len()
    );
  }
  let mut rng = Rng::new(seed ^ STREAM_SALT);
  let eligible_runs = eligible.into_iter().zip(HOST_RUNS);
  for (index, runs) in eligible_runs {
    let host = &hosts[index];
    recordings[index] =
      runs.iter().map(|&(source, outcome)| recording(&mut rng, host, source, outcome, language)).collect();
  }
  Ok(recordings)
}

fn is_eligible(host: &Host) -> bool {
  host.manager && host.runs > 0 && host.modified_at - host.started_at >= TimeDelta::minutes(MIN_HOST_SPAN_MINUTES)
}

/// One run of a host: its stamp inside the host's span, its tone, and the parts and transcript of its source.
fn recording(rng: &mut Rng, host: &Host, source: Source, outcome: Outcome, language: Language) -> Recording {
  let span_minutes = (host.modified_at - host.started_at).num_minutes() as u64;
  let offset =
    TimeDelta::minutes(rng.range(15, span_minutes - 15) as i64) + TimeDelta::milliseconds(rng.below(1_000) as i64);
  let stamp = host.started_at + offset;
  let run_id = format!("{:08x}", rng.next_u64() as u32);
  let stem = format!("{}_{run_id}", stamp.format("%Y-%m-%dT%H%M%S%.3fZ"));
  let seconds = match outcome {
    Outcome::Transcript => rng.range(3, 6),
    Outcome::UploadFailure => rng.range(1, 3),
  };
  let len = (seconds * SAMPLE_RATE + rng.below(SAMPLE_RATE)) as usize;
  let samples = tone(rng, len);
  let (transcript, failure) = match outcome {
    Outcome::Transcript => (Some(text::phrase(rng, language).to_string()), Value::Null),
    Outcome::UploadFailure => (None, json!({"stage": "upload", "error": UPLOAD_FAILURE})),
  };
  let parts = match source {
    Source::Upload => json!({
      (event_types::RUN_ID): run_id,
      "audio": audio_part("upload"),
      "startup": null,
      "failure": failure,
      "chunk_arrived_ms": [],
    }),
    Source::Relay => {
      let chunks = len.div_ceil(CHUNK_SAMPLES as usize) as u64;
      let arrived: Vec<u64> = (0..chunks).map(|k| FIRST_CHUNK_MS + k * CHUNK_MS + rng.below(8)).collect();
      let sent: Vec<u64> = arrived.iter().map(|ms| ms - 20).collect();
      let last = arrived.last().copied().unwrap_or(FIRST_CHUNK_MS);
      let startup = json!({
        "backend": BACKEND,
        "reached": "ready",
        "end": "stop",
        "error": null,
        "mic_open_ms": 120,
        "graph_ready_ms": 260,
        "first_frame_ms": 310,
        "first_sound_ms": FIRST_CHUNK_MS - 20,
        "end_ms": last + 60,
        "stop_ms": last + 20,
        "text_ms": last + 60 + rng.range(600, 900),
        "chunk_sent_ms": sent,
        "partial_shown_ms": [],
        "partial_samples": [],
        "frames": chunks,
        "samples": len,
        "audio_context_state": "running",
        "audio_context_rate": SAMPLE_RATE,
        "audio_context_settled_state": "running",
        "audio_context_resume": "not_needed",
        "mic_permission": "granted",
        "track_ready_state": "live",
        "track_muted": false,
        "devices": devices(),
        "user_agent": "synthetic-browser",
        (CLIENT_TS): stamp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
      });
      json!({
        (event_types::RUN_ID): run_id,
        "audio": audio_part("relay"),
        "startup": startup,
        "failure": failure,
        "chunk_arrived_ms": arrived,
      })
    }
  };
  Recording { stem, samples, parts, transcript }
}

fn audio_part(path: &str) -> Value {
  json!({"path": path, "backend": BACKEND, "devices": devices()})
}

fn devices() -> Value {
  json!({
    "input_device": INPUT_DEVICE,
    (DEVICE_CAPTURE_SETTINGS_FIELD): {
      "echoCancellation": true, "noiseSuppression": false, "autoGainControl": true, "sampleRate": SAMPLE_RATE
    },
    "output_device": OUTPUT_DEVICE,
    "communications_output_device": null,
    "device_error": null,
  })
}

/// A synthetic tone with a short fade in and out: a triangle wave at a seeded pitch and level, with a little noise.
/// Integer arithmetic keeps the samples the same on every host.
fn tone(rng: &mut Rng, len: usize) -> Vec<i16> {
  let pitch = rng.range(180, 260);
  let level = rng.range(2_500, 4_000) as i64;
  let fade = (SAMPLE_RATE / 20) as i64;
  let half = (SAMPLE_RATE / 2) as i64;
  (0..len)
    .map(|index| {
      let phase = ((index as u64 * pitch) % SAMPLE_RATE) as i64;
      let wave = if phase < half { 2 * phase - half } else { 3 * half - 2 * phase };
      let edge = (index as i64 + 1).min(len as i64 - index as i64).min(fade);
      let noise = rng.range(0, 60) as i64 - 30;
      (wave * level * edge / (half * fade) + noise).clamp(i16::MIN as i64, i16::MAX as i64) as i16
    })
    .collect()
}

/// Writes the recordings into `session_dir`'s `voice/` directory: each run's WAV and `.json` parts, and its transcript
/// when it has one, under the run's stem.
pub(crate) fn write(session_dir: &Path, recordings: &[Recording]) -> Result<()> {
  if recordings.is_empty() {
    return Ok(());
  }
  let voice_dir = session_dir.join("voice");
  fs::create_dir_all(&voice_dir).with_context(|| format!("cannot create {}", voice_dir.display()))?;
  for recording in recordings {
    let wav = voice_dir.join(format!("{}.wav", recording.stem));
    fs::write(&wav, wav_bytes(&recording.samples)).with_context(|| format!("cannot write {}", wav.display()))?;
    let json = voice_dir.join(format!("{}.json", recording.stem));
    fs::write(&json, recording.parts.to_string()).with_context(|| format!("cannot write {}", json.display()))?;
    if let Some(transcript) = &recording.transcript {
      let txt = voice_dir.join(format!("{}.txt", recording.stem));
      fs::write(&txt, transcript).with_context(|| format!("cannot write {}", txt.display()))?;
    }
  }
  Ok(())
}

/// The RIFF/WAVE bytes of mono 16-bit PCM at the recording rate, laid out as the voice feature's writer lays them.
fn wav_bytes(samples: &[i16]) -> Vec<u8> {
  let data_len = (samples.len() * 2) as u32;
  let mut bytes = Vec::with_capacity(44 + data_len as usize);
  bytes.extend_from_slice(b"RIFF");
  bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
  bytes.extend_from_slice(b"WAVEfmt ");
  bytes.extend_from_slice(&16_u32.to_le_bytes());
  bytes.extend_from_slice(&1_u16.to_le_bytes());
  bytes.extend_from_slice(&1_u16.to_le_bytes());
  bytes.extend_from_slice(&(SAMPLE_RATE as u32).to_le_bytes());
  bytes.extend_from_slice(&(SAMPLE_RATE as u32 * 2).to_le_bytes());
  bytes.extend_from_slice(&2_u16.to_le_bytes());
  bytes.extend_from_slice(&16_u16.to_le_bytes());
  bytes.extend_from_slice(b"data");
  bytes.extend_from_slice(&data_len.to_le_bytes());
  for sample in samples {
    bytes.extend_from_slice(&sample.to_le_bytes());
  }
  bytes
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use axum::body::Body;
  use axum::http::{Request, StatusCode};
  use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME};
  use charliebot_core::credentials::load_credentials;
  use charliebot_core::event_types::{CONFIG_RELOAD_FAILED_EVENT, CREDENTIALS_RELOAD_FAILED_EVENT};
  use charliebot_core::hot_reload::HotReload;
  use charliebot_registry::store_hooks::store_hooks;
  use charliebot_registry::{FeatureContext, Registry, StartupState};
  use charliebot_store::Store;
  use chrono::NaiveDate;
  use http_body_util::BodyExt;
  use tower::ServiceExt;

  use super::*;

  /// One worker, which takes no recording, and `HOSTS` managers with a run and a day of span each.
  fn hosts() -> Vec<Host> {
    let started_at = NaiveDate::from_ymd_opt(2026, 1, 5).and_then(|day| day.and_hms_opt(9, 0, 0)).unwrap();
    (0..=HOSTS)
      .map(|index| Host {
        manager: index > 0,
        runs: 1,
        started_at: started_at + TimeDelta::days(index as i64),
        modified_at: started_at + TimeDelta::days(index as i64) + TimeDelta::hours(24),
      })
      .collect()
  }

  /// The recording rows that the voice feature's own list route answers for a home at `home`.
  async fn listed_rows(home: &Path) -> Vec<Value> {
    let mut registry = Registry::new();
    registry.register_package("features.voice", charliebot_voice::register).unwrap();
    let registry = Arc::new(registry);
    let cfg = registry.load_config(home).unwrap();
    let store = Store::new(cfg, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).unwrap();
    let config_registry = Arc::clone(&registry);
    let config_home = home.to_path_buf();
    let credentials_home = home.to_path_buf();
    let features = Arc::new(FeatureContext {
      config: Arc::new(HotReload::new(
        home.join(CONFIG_FILENAME),
        CONFIG_RELOAD_FAILED_EVENT,
        Box::new(move || config_registry.load_config(&config_home)),
      )),
      credentials: Arc::new(HotReload::new(
        home.join(CREDENTIALS_FILENAME),
        CREDENTIALS_RELOAD_FAILED_EVENT,
        Box::new(move || load_credentials(&credentials_home)),
      )),
      store: Arc::new(store),
      registry: Arc::clone(&registry),
      startup: Arc::new(StartupState::default()),
    });
    let route = registry.routers().iter().find(|route| route.claims("/api/voice/recordings")).unwrap();
    let router = (route.build)(&features);
    let request = Request::get("/api/voice/recordings?limit=50").body(Body::empty()).unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let listed: Value = serde_json::from_slice(&body).unwrap();
    listed["recordings"].as_array().unwrap().clone()
  }

  /// The seeded recordings load through the voice feature's list route: each run is one row, with the session it
  /// belongs to, its WAV's duration and levels, and the transcript or the failure its run recorded.
  #[tokio::test]
  #[ignore = "integration"]
  async fn the_seeded_recordings_load_through_the_voice_feature_reader() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    let plan = plan(Shape::ServeTaskTree, &hosts(), 1, Language::English).unwrap();
    let mut seeded: Vec<(String, String)> = Vec::new();
    let indexed_session_runs = plan.iter().enumerate();
    for (index, runs) in indexed_session_runs {
      if runs.is_empty() {
        continue;
      }
      let id = format!("synthetic-session-{index}");
      let session_dir = sessions.join(&id);
      fs::create_dir_all(&session_dir).unwrap();
      let metadata = json!({"id": id, "name": format!("Synthetic session {index}")});
      fs::write(session_dir.join("metadata.json"), metadata.to_string()).unwrap();
      write(&session_dir, runs).unwrap();
      seeded.extend(runs.iter().map(|recording| (id.clone(), recording.stem.clone())));
    }
    assert_eq!(seeded.len(), HOST_RUNS.iter().map(|runs| runs.len()).sum::<usize>());

    let rows = listed_rows(home.path()).await;

    let mut listed: Vec<(String, String)> = rows
      .iter()
      .map(|row| (row["session_id"].as_str().unwrap().to_string(), row["stem"].as_str().unwrap().to_string()))
      .collect();
    listed.sort();
    seeded.sort();
    assert_eq!(listed, seeded, "every seeded run is one listed row");
    for row in &rows {
      let index = row["session_id"].as_str().unwrap().trim_start_matches("synthetic-session-");
      assert_eq!(row["session_name"], format!("Synthetic session {index}"));
      assert!(row["audio_url"].as_str().unwrap().starts_with("/absolute_filepath/"), "{row}");
      assert!(row["duration_s"].as_f64().unwrap() >= 1.0, "{row}");
      assert_eq!(row["digital_silence"], false, "{row}");
      assert!(row["peak_dbfs"].is_number() && row["rms_dbfs"].is_number(), "{row}");
      assert_eq!(row["backend"], BACKEND);
      assert!(row["input_device"] == INPUT_DEVICE, "{row}");
      assert!(row["transcript"].is_string() || row["failure"].is_object(), "{row}");
    }
    let relay_rows = rows.iter().filter(|row| row["reached"] == "ready").count();
    assert_eq!(relay_rows, 2, "the two relay runs carry a startup report");
  }
}
