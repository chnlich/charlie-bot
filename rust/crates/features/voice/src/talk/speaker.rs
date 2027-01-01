//! Whose voice an utterance is: the CAM++ speaker model (zh-en, Apache-2.0), which turns speech into 192 numbers, run
//! on this host. The model file lies outside the repository at [`model_path`]:
//!
//! - source: <https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx>
//! - sha256: [`MODEL_SHA256`]
//!
//! It runs through the `sherpa-onnx` crate, which makes the model's features. [`THRESHOLD`] was measured with that
//! library, so another way of running the model needs a new measurement.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};

/// The rate of the samples every function here takes: the page's microphone rate.
pub(super) const RATE: u32 = 16_000;
/// Numbers in one voice.
pub(super) const DIMENSIONS: usize = 192;
/// A score below this is another voice. At 0.25 the model rejects the person in 1.8% of utterances of 1 s.
pub(super) const THRESHOLD: f32 = 0.25;
/// A score on [`MIN_SPEECH`] of speech from here on is clearly the person: the gate lets the utterance go without
/// waiting for more speech. At this bar other voices passed no more often than with [`THRESHOLD`] on more speech.
pub(super) const SURE: f32 = 0.30;
/// The model cannot tell voices apart under this much speech.
pub(super) const MIN_SPEECH: usize = RATE as usize;
const MODEL_SHA256: &str = "53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b";
const MODEL_FILE: &str = "3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx";

/// The window the speech detector measures, 20 ms.
const VOICE_WINDOW: usize = RATE as usize / 50;
/// A window is speech when its level above 300 Hz reaches this, and also this share of the utterance's loudest
/// window: a car's noise lies mostly below 100 Hz.
const VOICE_FLOOR: f32 = 0.004;
const VOICE_SHARE: f32 = 0.12;
/// A pause up to this many windows (0.5 s) between loud ones stays in the speech. The model was measured on unbroken
/// speech: windows joined across the cuts score other voices much nearer to the person.
const PAUSE_WINDOWS: usize = 25;

/// A unit vector that names one voice.
pub(super) type Voice = Vec<f32>;

pub(super) fn model_path(home: &Path) -> PathBuf {
  home.join("models").join(MODEL_FILE)
}

/// Audio that arrives in parts, and the speech in it. Each window's level is measured once. [`Heard::speech_len`] still
/// walks all the levels on each call, because the bar for speech rises with the loudest window.
#[derive(Default)]
pub(super) struct Heard {
  samples: Vec<f32>,
  /// The level of each full window of `samples`.
  levels: Vec<f32>,
  filter: HighPass,
}

/// A first-order high pass at 300 Hz.
#[derive(Default, Clone, Copy)]
struct HighPass {
  input: f32,
  output: f32,
}

impl HighPass {
  /// The level of `window` above 300 Hz.
  fn level(&mut self, window: &[f32]) -> f32 {
    let keep = (-std::f32::consts::TAU * 300.0 / RATE as f32).exp();
    let mut power = 0.0;
    for &sample in window {
      self.output = keep * (self.output + sample - self.input);
      self.input = sample;
      power += self.output * self.output;
    }
    (power / window.len() as f32).sqrt()
  }
}

impl Heard {
  pub(super) fn push(&mut self, more: &[f32]) {
    self.samples.extend_from_slice(more);
    while let Some(window) = self.samples.as_chunks::<VOICE_WINDOW>().0.get(self.levels.len()) {
      let level = self.filter.level(window);
      self.levels.push(level);
    }
  }

  pub(super) fn samples(&self) -> &[f32] {
    &self.samples
  }

  /// The windows that are speech: those loud enough, with the short pauses between them.
  fn spoken(&self) -> Vec<&[f32]> {
    let tail = &self.samples[self.levels.len() * VOICE_WINDOW..];
    let tail_level = (!tail.is_empty()).then(|| {
      let mut filter = self.filter;
      filter.level(tail)
    });
    let levels = || self.levels.iter().copied().chain(tail_level);
    let floor = levels().fold(0.0f32, f32::max) * VOICE_SHARE;
    let floor = floor.max(VOICE_FLOOR);
    let mut spoken = Vec::new();
    let (mut quiet, mut loud_seen) = (Vec::new(), false);
    for (window, level) in self.samples.chunks(VOICE_WINDOW).zip(levels()) {
      if level < floor {
        quiet.push(window);
        continue;
      }
      if loud_seen && quiet.len() <= PAUSE_WINDOWS {
        spoken.append(&mut quiet);
      }
      quiet.clear();
      loud_seen = true;
      spoken.push(window);
    }
    spoken
  }

  /// The samples [`Heard::speech`] holds.
  pub(super) fn speech_len(&self) -> usize {
    self.spoken().iter().map(|window| window.len()).sum()
  }

  pub(super) fn speech(&self) -> Vec<f32> {
    self.spoken().concat()
  }
}

/// The speech of `samples`: its 20 ms windows that are loud enough, with the short pauses between them.
pub(super) fn speech(samples: &[f32]) -> Vec<f32> {
  let mut heard = Heard::default();
  heard.push(samples);
  heard.speech()
}

pub(super) struct Model {
  extractor: SpeakerEmbeddingExtractor,
}

impl Model {
  fn load(path: &Path) -> anyhow::Result<Self> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    let digest: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    anyhow::ensure!(digest == MODEL_SHA256, "the model file's sha256 is {digest}");
    let config = SpeakerEmbeddingExtractorConfig {
      model: Some(path.to_string_lossy().into_owned()),
      num_threads: 1,
      ..Default::default()
    };
    let extractor = SpeakerEmbeddingExtractor::create(&config)
      .ok_or_else(|| anyhow::anyhow!("the speaker model did not load"))?;
    Ok(Self { extractor })
  }

  /// The voice of `samples`, which hold speech alone.
  pub(super) fn voice(&self, samples: &[f32]) -> anyhow::Result<Voice> {
    let stream = self.extractor.create_stream().ok_or_else(|| anyhow::anyhow!("no stream"))?;
    stream.accept_waveform(RATE as i32, samples);
    stream.input_finished();
    anyhow::ensure!(self.extractor.is_ready(&stream), "too little speech for the model");
    let numbers = self.extractor.compute(&stream).ok_or_else(|| anyhow::anyhow!("no embedding"))?;
    anyhow::ensure!(numbers.len() == DIMENSIONS, "the model answered {} numbers", numbers.len());
    unit(numbers).ok_or_else(|| anyhow::anyhow!("the model answered no direction"))
  }
}

/// `numbers` at length 1, or `None` when they have no direction.
pub(super) fn unit(mut numbers: Vec<f32>) -> Option<Voice> {
  let length = numbers.iter().map(|x| x * x).sum::<f32>().sqrt();
  if !length.is_normal() {
    return None;
  }
  numbers.iter_mut().for_each(|x| *x /= length);
  Some(numbers)
}

pub(super) fn similarity(a: &[f32], b: &[f32]) -> f32 {
  a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// The host's model, loaded at its first use and then kept. A load that fails is tried again at the next use.
pub(super) fn model(home: &Path) -> anyhow::Result<Arc<Model>> {
  static LOADED: Mutex<Option<(PathBuf, Arc<Model>)>> = Mutex::new(None);
  let path = model_path(home);
  let mut loaded = LOADED.lock().expect("the speaker model lock");
  if let Some((from, model)) = loaded.as_ref()
    && *from == path
  {
    return Ok(model.clone());
  }
  let model = Arc::new(Model::load(&path)?);
  *loaded = Some((path, model.clone()));
  Ok(model)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_short_pause_stays_in_the_speech_and_a_long_one_and_the_ends_go() {
    let tenths = |n: usize, level: f32| -> Vec<f32> {
      (0..n * RATE as usize / 10).map(|i| level * (i as f32).sin()).collect()
    };
    let (loud, short, long) = (tenths(2, 0.5), tenths(4, 0.0), tenths(8, 0.0));
    let heard =
      speech(&[&long[..], &loud, &short, &loud, &long, &loud, &long].concat()).len() as f32;
    // Three loud parts and the one short pause; the high pass rings into the window after a loud part.
    let expected = (3 * loud.len() + short.len()) as f32;
    assert!((heard - expected).abs() <= (3 * VOICE_WINDOW) as f32, "{heard} against {expected}");
  }
}
