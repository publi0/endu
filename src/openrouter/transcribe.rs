//! Shared transcription result types plus the authoritative 16 kHz WAV/base64
//! encoding and chunk boundaries used by the provider chain.

use std::io::Cursor;
use std::ops::Range;

use color_eyre::Result;

use super::StepReport;
use super::stats::Failure;

/// HEX hands the transcriber normalized 16 kHz mono samples.
pub const SAMPLE_RATE: u32 = 16_000;
const QUIET_SEARCH_SECONDS: usize = 10;
const QUIET_FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 10;

/// The message of [`NoSpeech`], which listeners match after it becomes text.
pub const NO_SPEECH: &str = "No speech was detected.";

/// A live session had already sent audio when the finished clip turned out
/// to hold no speech. The session stops at once and the dictation fails;
/// there is nothing worth keeping for recovery.
#[derive(Debug)]
pub struct NoSpeech;

impl std::fmt::Display for NoSpeech {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(NO_SPEECH)
    }
}

impl std::error::Error for NoSpeech {}

/// A finished transcription. `report` is `None` when nothing was sent
/// because the clip was empty or had no speech.
pub struct Transcription {
    pub text: String,
    pub report: Option<StepReport>,
}

/// Every model in the chain failed.
#[derive(Debug)]
pub(crate) struct ChainFailure {
    pub failures: Vec<Failure>,
    pub executions: Vec<super::report::ExecutionReport>,
}

impl std::fmt::Display for ChainFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.failures.is_empty() {
            return formatter.write_str("No transcription models are configured");
        }
        let failures: Vec<String> = self
            .failures
            .iter()
            .map(|failure| failure.detail.clone())
            .collect();
        write!(
            formatter,
            "Transcription failed on every model: {}",
            failures.join("; ")
        )
    }
}

impl std::error::Error for ChainFailure {}

/// Billing details OpenRouter returns with a transcription.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Usage {
    pub tokens: u64,
    pub cost_usd: f64,
    pub cost_reported: bool,
}

pub(crate) fn encode_wav(samples: &[f32]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut buffer = Cursor::new(Vec::with_capacity(44 + samples.len() * 2));
    {
        let mut writer = hound::WavWriter::new(&mut buffer, spec)?;
        for sample in samples {
            let sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            writer.write_sample((sample * f32::from(i16::MAX)).round() as i16)?;
        }
        writer.finalize()?;
    }
    Ok(buffer.into_inner())
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        output.push(ALPHABET[(n >> 18) as usize & 63] as char);
        output.push(ALPHABET[(n >> 12) as usize & 63] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    output
}

/// Split long audio into chunks of at most `max_len` samples, cutting at the
/// quietest 100 ms frame within the last few seconds before each boundary.
pub(crate) fn chunk_ranges(samples: &[f32], max_len: usize) -> Vec<Range<usize>> {
    let max_len = max_len.max(QUIET_FRAME_SAMPLES * 2);
    let search = (QUIET_SEARCH_SECONDS * SAMPLE_RATE as usize).min(max_len / 2);
    let mut ranges = Vec::new();
    let mut start = 0;
    while samples.len() - start > max_len {
        let window_end = start + max_len;
        let window_start = window_end - search;
        let mut best = (f32::INFINITY, window_end);
        let mut frame = window_start;
        while frame + QUIET_FRAME_SAMPLES <= window_end {
            let energy: f32 = samples[frame..frame + QUIET_FRAME_SAMPLES]
                .iter()
                .map(|sample| sample * sample)
                .sum();
            if energy < best.0 {
                best = (energy, frame + QUIET_FRAME_SAMPLES / 2);
            }
            frame += QUIET_FRAME_SAMPLES;
        }
        ranges.push(start..best.1);
        start = best.1;
    }
    ranges.push(start..samples.len());
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode_base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn wav_is_16_bit_mono_16k_and_clamps() {
        let wav = encode_wav(&[0.0, 1.0, -1.0, 2.0, f32::NAN]).unwrap();
        let reader = hound::WavReader::new(Cursor::new(wav)).unwrap();
        let spec = reader.spec();
        assert_eq!(
            (spec.channels, spec.sample_rate, spec.bits_per_sample),
            (1, 16_000, 16)
        );
        let samples: Vec<i16> = reader
            .into_samples()
            .map(|sample| sample.unwrap())
            .collect();
        assert_eq!(samples, [0, i16::MAX, -i16::MAX, i16::MAX, 0]);
    }

    #[test]
    fn short_audio_is_one_chunk() {
        assert_eq!(
            chunk_ranges(&vec![0.1; 1_000], 16_000 * 120),
            vec![0..1_000]
        );
    }

    #[test]
    fn long_audio_splits_at_the_quietest_frame_and_covers_everything() {
        let rate = SAMPLE_RATE as usize;
        let mut samples = vec![0.5; rate * 50];
        // A silent gap 2 s before the 20 s boundary.
        let gap = rate * 18;
        samples[gap..gap + QUIET_FRAME_SAMPLES].fill(0.0);
        let ranges = chunk_ranges(&samples, rate * 20);
        assert_eq!(ranges.first().unwrap().start, 0);
        assert_eq!(ranges.last().unwrap().end, samples.len());
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        assert!(ranges.iter().all(|range| range.len() <= rate * 20));
        assert_eq!(ranges[0].end, gap + QUIET_FRAME_SAMPLES / 2);
    }
}
