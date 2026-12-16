//! Sample-rate conversion for the voice feature. One module owns both converters.
//!
//! `resample_clip` converts a whole decoded clip for the upload decoder. `StreamResampler` converts live audio in
//! chunks and carries its filter state from one chunk to the next, for the 24 kHz input of the OpenAI Realtime session.

use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{Fft, FixedSync, Resampler};

/// Input frames per resampler chunk. At 16 kHz to 24 kHz a chunk is 1024 input frames and 1536 output frames.
const RESAMPLE_CHUNK_FRAMES: usize = 1024;

/// The samples at `target_rate`, resampled with an FFT resampler.
/// Its delay is a whole number of frames at both rates, so the output starts on the input's first frame.
/// A sinc resampler truncates a fractional delay and shifts the output by up to one frame.
pub(crate) fn resample_clip(
  samples: &[f32],
  rate: u32,
  target_rate: u32,
) -> Result<Vec<f32>, String> {
  if rate == target_rate {
    return Ok(samples.to_vec());
  }
  let mut resampler = fft(rate, target_rate)?;
  let input = vec![samples.to_vec()];
  let input_adapter =
    SequentialSliceOfVecs::new(&input, 1, samples.len()).map_err(|error| error.to_string())?;
  let needed = resampler.process_all_needed_output_len(samples.len());
  let mut output = vec![vec![0.0_f32; needed]];
  let produced = {
    let mut output_adapter =
      SequentialSliceOfVecs::new_mut(&mut output, 1, needed).map_err(|error| error.to_string())?;
    let (_, produced) = resampler
      .process_all_into_buffer(&input_adapter, &mut output_adapter, samples.len(), None)
      .map_err(|error| error.to_string())?;
    produced
  };
  let mut mono = output.swap_remove(0);
  mono.truncate(produced);
  Ok(mono)
}

fn fft(rate: u32, target_rate: u32) -> Result<Fft<f32>, String> {
  Fft::<f32>::new(rate as usize, target_rate as usize, RESAMPLE_CHUNK_FRAMES, 1, FixedSync::Both)
    .map_err(|error| error.to_string())
}

/// A converter for audio that arrives in pieces. It works on fixed blocks of the input and waits for each block to
/// fill, so its output does not depend on how the input is cut into `push` calls.
pub(crate) struct StreamResampler {
  fft: Fft<f32>,
  /// Input frames that do not yet fill a block.
  pending: Vec<f32>,
  /// Input frames pushed so far.
  input_frames: usize,
  /// Output frames returned so far, after the filter's startup delay is dropped.
  output_frames: usize,
  /// Startup-delay frames still to drop from the front of the output.
  frames_to_trim: usize,
}

impl StreamResampler {
  pub(crate) fn new(rate: u32, target_rate: u32) -> Result<Self, String> {
    let fft = fft(rate, target_rate)?;
    let frames_to_trim = fft.output_delay();
    Ok(Self { fft, pending: Vec::new(), input_frames: 0, output_frames: 0, frames_to_trim })
  }

  /// The output frames that the input pushed so far completes. Input short of a whole block waits for the next push.
  pub(crate) fn push(&mut self, samples: &[f32]) -> Result<Vec<f32>, String> {
    self.input_frames += samples.len();
    self.pending.extend_from_slice(samples);
    let block_frames = self.fft.input_frames_next();
    let mut out = Vec::new();
    while self.pending.len() >= block_frames {
      let block: Vec<f32> = self.pending.drain(..block_frames).collect();
      out.extend(self.process_block(&block)?);
    }
    Ok(out)
  }

  /// The output that is left after the last push. The last partial block is padded with silence and the filter's
  /// delay is flushed, so the whole stream holds the input length times the ratio, rounded up.
  pub(crate) fn finish(&mut self) -> Result<Vec<f32>, String> {
    let expected = (self.input_frames as f64 * self.fft.resample_ratio()).ceil() as usize;
    let block_frames = self.fft.input_frames_next();
    let mut out = Vec::new();
    if !self.pending.is_empty() {
      let mut block = std::mem::take(&mut self.pending);
      block.resize(block_frames, 0.0);
      out.extend(self.process_block(&block)?);
    }
    while self.output_frames < expected {
      out.extend(self.process_block(&vec![0.0; block_frames])?);
    }
    out.truncate(out.len() - (self.output_frames - expected));
    self.output_frames = expected;
    Ok(out)
  }

  fn process_block(&mut self, block: &[f32]) -> Result<Vec<f32>, String> {
    let input = vec![block.to_vec()];
    let input_adapter =
      SequentialSliceOfVecs::new(&input, 1, block.len()).map_err(|error| error.to_string())?;
    let frames = self.fft.output_frames_max();
    let mut output = vec![vec![0.0_f32; frames]];
    let produced = {
      let mut output_adapter = SequentialSliceOfVecs::new_mut(&mut output, 1, frames)
        .map_err(|error| error.to_string())?;
      let (_, produced) = self
        .fft
        .process_into_buffer(&input_adapter, &mut output_adapter, None)
        .map_err(|error| error.to_string())?;
      produced
    };
    let mut kept = output.swap_remove(0);
    kept.truncate(produced);
    let skipped = self.frames_to_trim.min(kept.len());
    self.frames_to_trim -= skipped;
    kept.drain(..skipped);
    self.output_frames += kept.len();
    Ok(kept)
  }
}

/// The sample as signed 16-bit PCM, rounded and clipped as libswresample converts it.
pub(crate) fn to_s16(sample: f32) -> i16 {
  (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// The samples of little-endian 16-bit PCM, scaled to [-1, 1). A byte count that splits a sample is an error.
pub(crate) fn s16_le_to_f32(bytes: &[u8]) -> Result<Vec<f32>, String> {
  if !bytes.len().is_multiple_of(2) {
    return Err(format!("PCM16 audio has an odd byte count: {}", bytes.len()));
  }
  let (pairs, _) = bytes.as_chunks::<2>();
  Ok(pairs.iter().map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0).collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  const PI: f32 = std::f32::consts::PI;

  fn tone(frames: usize, rate: f32, hz: f32) -> Vec<f32> {
    (0..frames).map(|n| 0.5 * (2.0 * PI * hz * n as f32 / rate).sin()).collect()
  }

  /// Push `samples` in pieces whose sizes cycle through `pieces`, then finish.
  fn stream_in_pieces(samples: &[f32], pieces: &[usize]) -> Vec<f32> {
    let mut resampler = StreamResampler::new(16_000, 24_000).expect("build the stream resampler");
    let mut out = Vec::new();
    let mut start = 0;
    let mut sizes = pieces.iter().cycle();
    while start < samples.len() {
      let end = (start + sizes.next().expect("piece sizes are not empty")).min(samples.len());
      out.extend(resampler.push(&samples[start..end]).expect("push a piece"));
      start = end;
    }
    out.extend(resampler.finish().expect("finish the stream"));
    out
  }

  #[test]
  fn stream_output_is_three_halves_of_the_input_rounded_up() {
    let samples = tone(16_000, 16_000.0, 440.0);
    assert_eq!(stream_in_pieces(&samples, &[333]).len(), 24_000);
    assert_eq!(stream_in_pieces(&samples[..1_001], &[7]).len(), 1_502);
  }

  #[test]
  fn stream_output_does_not_depend_on_how_the_input_is_cut() {
    let samples = tone(16_000, 16_000.0, 440.0);
    let whole = stream_in_pieces(&samples, &[samples.len()]);
    assert_eq!(stream_in_pieces(&samples, &[1]), whole);
    assert_eq!(stream_in_pieces(&samples, &[7, 1_000, 512]), whole);
  }

  #[test]
  fn stream_matches_the_whole_clip_converter_and_keeps_the_tone() {
    let samples = tone(16_000, 16_000.0, 1_000.0);
    let streamed = stream_in_pieces(&samples, &[333, 1_024, 5]);
    let clip = resample_clip(&samples, 16_000, 24_000).expect("convert the clip");
    assert_eq!(streamed.len(), clip.len());
    let body = 2_400..21_600;
    let worst = streamed[body.clone()]
      .iter()
      .zip(&clip[body.clone()])
      .map(|(a, b)| (a - b).abs())
      .fold(0.0, f32::max);
    assert!(worst < 1e-6, "the stream and the clip differ by {worst}");
    // A 1 kHz tone has two zero crossings per millisecond: 1600 over the 0.8 s body, to within a crossing at each end.
    let crossings =
      streamed[body.clone()].windows(2).filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0)).count();
    assert!(crossings.abs_diff(1_600) <= 2, "{crossings} zero crossings");
    // The steepest step of a 0.5-amplitude 1 kHz tone at 24 kHz is 0.131; a discontinuity at a chunk edge is larger.
    let steepest =
      streamed[body].windows(2).map(|pair| (pair[1] - pair[0]).abs()).fold(0.0, f32::max);
    assert!(steepest < 0.14, "a step of {steepest} in the body");
  }

  #[test]
  fn s16_round_trip_and_odd_byte_count() {
    assert_eq!(to_s16(1.0), 32_767);
    assert_eq!(to_s16(-1.0), -32_768);
    assert_eq!(s16_le_to_f32(&[0x00, 0x40, 0x00, 0xc0]).expect("two samples"), [0.5, -0.5]);
    assert_eq!(
      s16_le_to_f32(&[0x00]).expect_err("a split sample is refused"),
      "PCM16 audio has an odd byte count: 1"
    );
  }
}
