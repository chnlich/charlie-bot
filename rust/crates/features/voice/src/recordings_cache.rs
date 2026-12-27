//! In-memory cache of WAV facts for the recent recordings list.
//!
//! [`cached_wav_facts`] keeps each WAV's duration, digital-silence flag, peak, and RMS in process memory, keyed by
//! file length and modification time, so an unchanged WAV is read in full once per server run.

use std::collections::HashMap;
use std::fs;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use crate::wav;

/// What a row takes from its WAV's samples: the duration, the digital-silence flag, the peak and the RMS.
pub(crate) type WavFacts = (f64, bool, Option<f64>, Option<f64>);

/// One WAV's cache entry: the facts beside the length and modification time of the file they were read from.
type WavSlot = Arc<Mutex<Option<(u64, SystemTime, WavFacts)>>>;

/// [`wav_levels`] of the WAV at *path*, kept in memory while the file keeps the length and modification time in
/// *metadata*. Each path has its own lock, held across the read, so a request and the start's read-ahead read a file
/// once between them.
pub(crate) fn cached_wav_facts(path: &Path, metadata: &Metadata) -> io::Result<WavFacts> {
  static CACHE: LazyLock<Mutex<HashMap<PathBuf, WavSlot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
  let slot = CACHE
    .lock()
    .expect("the WAV facts cache is not poisoned")
    .entry(path.to_path_buf())
    .or_default()
    .clone();
  let mut held = slot.lock().expect("the WAV facts slot is not poisoned");
  let (length, modified) = (metadata.len(), metadata.modified()?);
  if let Some((cached_length, cached_modified, facts)) = *held
    && (cached_length, cached_modified) == (length, modified)
  {
    return Ok(facts);
  }
  let facts = wav_levels(&fs::read(path)?)?;
  *held = Some((length, modified, facts));
  Ok(facts)
}

/// One WAV's duration, digital-silence flag and levels: the peak and the RMS of every sample, in dBFS. A WAV that
/// holds no non-zero sample is digital silence with no levels, and so is an empty one.
pub(crate) fn wav_levels(bytes: &[u8]) -> io::Result<WavFacts> {
  let wave = wav::read(bytes)
    .map_err(|error| io::Error::other(format!("recording WAV does not parse: {error}")))?;
  if wave.sample_width != 2 {
    return Err(io::Error::other(format!(
      "recording WAV holds {}-bit samples",
      wave.sample_width * 8
    )));
  }
  let frame_bytes = usize::from(wave.channels) * 2;
  let frames = wave.frames.len() / frame_bytes;
  // The peak is an i32: `i16::MIN`'s magnitude is one past i16's range.
  let mut peak: i32 = 0;
  let mut sum_squares = 0_u128;
  let mut samples = 0_u128;
  for chunk in wave.frames.as_chunks::<2>().0 {
    let sample = i16::from_le_bytes(*chunk);
    peak = peak.max(i32::from(sample).abs());
    sum_squares += u128::from(sample.unsigned_abs()) * u128::from(sample.unsigned_abs());
    samples += 1;
  }
  let duration = round(frames as f64 / f64::from(wave.frame_rate), 2);
  if samples == 0 || peak == 0 {
    return Ok((duration, true, None, None));
  }
  let full_scale = 32768.0_f64;
  let peak_dbfs = round(20.0 * (f64::from(peak) / full_scale).log10(), 1);
  let rms = (sum_squares as f64 / samples as f64).sqrt();
  let rms_dbfs = round(20.0 * (rms / full_scale).log10(), 1);
  Ok((duration, false, Some(peak_dbfs), Some(rms_dbfs)))
}

fn round(value: f64, decimals: u32) -> f64 {
  let factor = 10_f64.powi(decimals as i32);
  (value * factor).round() / factor + 0.0
}
