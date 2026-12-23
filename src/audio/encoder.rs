//! Encodes PCM within the server's bandwidth limit.

use std::time::Duration;

use opus::{Application, Bitrate, Channels, Encoder};

pub const SAMPLE_RATE: usize = 48_000;
/// Interleaved 16 bit stereo
pub const BYTES_PER_SAMPLE: usize = 4;

const MAX_BITRATE: usize = 192_000;
/// Below this, longer packets with less overhead sound better
const COMFORTABLE_BITRATE: usize = 32_000;
const MIN_BITRATE: usize = 8_000;
const MAX_PACKET_BYTES: usize = 1000;
/// The server counts 32 bytes for IP, UDP and encryption, the rest is for Mumble's own header
const OVERHEAD_BYTES: usize = 42;

/// How audio is divided into packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub frame_ms: usize,
    /// Bits per second, excluding overhead
    pub bitrate: usize,
    /// Upper limit for any single packet, as the server silently drops those exceeding the limit
    pub max_bytes: usize,
}

impl Format {
    /// The best format for a limit in bits per second including overhead.
    pub fn for_bandwidth(limit: Option<u32>) -> Format {
        let mut format = Format::with_frame(20, limit);
        for frame_ms in [40, 60] {
            if format.bitrate >= COMFORTABLE_BITRATE {
                break;
            }
            format = Format::with_frame(frame_ms, limit);
        }
        let min_bytes = MIN_BITRATE * format.frame_ms / 8000;
        Format {
            bitrate: format.bitrate.max(MIN_BITRATE),
            max_bytes: format.max_bytes.max(min_bytes),
            ..format
        }
    }

    fn with_frame(frame_ms: usize, limit: Option<u32>) -> Format {
        let max_bytes = match limit {
            Some(limit) => {
                // 5% safety margin
                let usable = limit as u64 * 95 / 100;
                let packet = usize::try_from(usable * frame_ms as u64 / 8000).unwrap_or(usize::MAX);
                packet.saturating_sub(OVERHEAD_BYTES).min(MAX_PACKET_BYTES)
            }
            None => MAX_PACKET_BYTES,
        };
        Format {
            frame_ms,
            bitrate: (max_bytes * 8000 / frame_ms).min(MAX_BITRATE),
            max_bytes,
        }
    }

    pub fn duration(&self) -> Duration {
        Duration::from_millis(self.frame_ms as u64)
    }

    /// Size of a frame of PCM.
    pub fn pcm_bytes(&self) -> usize {
        self.frame_ms * SAMPLE_RATE / 1000 * BYTES_PER_SAMPLE
    }
}

pub struct FrameEncoder {
    encoder: Encoder,
    format: Format,
    /// The volume at the end of the previous frame
    gain: f32,
    samples: Vec<f32>,
}

impl FrameEncoder {
    pub fn new(format: Format, gain: f32) -> opus::Result<Self> {
        let mut encoder = Encoder::new(SAMPLE_RATE as u32, Channels::Stereo, Application::Audio)?;
        encoder.set_vbr(true)?;
        encoder.set_vbr_constraint(true)?;
        encoder.set_bitrate(Bitrate::Bits(format.bitrate as i32))?;
        Ok(Self {
            encoder,
            format,
            gain,
            samples: Vec::new(),
        })
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn set_format(&mut self, format: Format) -> opus::Result<()> {
        if format != self.format {
            self.encoder.set_bitrate(Bitrate::Bits(format.bitrate as i32))?;
            self.format = format;
        }
        Ok(())
    }

    /// Encodes one frame, which is padded with silence if `pcm` is too short.
    pub fn encode(&mut self, pcm: &[u8], gain: f32) -> opus::Result<Vec<u8>> {
        let frame_samples = self.format.pcm_bytes() / BYTES_PER_SAMPLE;
        // Changing the volume gradually avoids clicks
        let step = (gain - self.gain) / frame_samples as f32;
        let mut current = self.gain;
        self.samples.clear();
        for sample in pcm.as_chunks::<BYTES_PER_SAMPLE>().0 {
            current += step;
            for channel in sample.as_chunks().0 {
                let value = i16::from_le_bytes(*channel);
                self.samples.push(f32::from(value) / 32768.0 * current);
            }
        }
        self.samples.resize(frame_samples * 2, 0.0);
        self.gain = gain;
        self.encoder.encode_vec_float(&self.samples, self.format.max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the server counts at most for a format
    fn bandwidth(format: Format) -> usize {
        (format.max_bytes + OVERHEAD_BYTES) * 8000 / format.frame_ms
    }

    #[test]
    fn unlimited_or_generous_bandwidth_gives_best_quality() {
        for limit in [None, Some(558_000), Some(u32::MAX)] {
            let format = Format::for_bandwidth(limit);
            assert_eq!((format.frame_ms, format.bitrate), (20, 192_000), "{limit:?}");
            assert_eq!(format.max_bytes, 1000);
        }
    }

    #[test]
    fn typical_limits_reduce_bitrate() {
        let format = Format::for_bandwidth(Some(72_000));
        assert_eq!(format.frame_ms, 20);
        assert!((48_000..=52_000).contains(&format.bitrate), "{format:?}");

        let format = Format::for_bandwidth(Some(128_000));
        assert!((100_000..=105_000).contains(&format.bitrate), "{format:?}");
    }

    #[test]
    fn low_limits_use_longer_packets() {
        assert_eq!(Format::for_bandwidth(Some(48_000)).frame_ms, 40);
        assert_eq!(Format::for_bandwidth(Some(24_000)).frame_ms, 60);
    }

    #[test]
    fn never_exceeds_limit_unless_impossible() {
        for limit in (16_000..600_000).step_by(500) {
            let format = Format::for_bandwidth(Some(limit));
            assert!(bandwidth(format) <= limit as usize * 95 / 100, "{limit}: {format:?}");
            assert!(format.bitrate <= format.max_bytes * 8000 / format.frame_ms);
        }
    }

    #[test]
    fn bitrate_has_a_minimum() {
        for limit in [0, 1, 5000, 10_000] {
            let format = Format::for_bandwidth(Some(limit));
            assert_eq!((format.frame_ms, format.bitrate, format.max_bytes), (60, 8000, 60));
        }
    }

    #[test]
    fn packets_respect_the_size_limit() {
        // Noise is the hardest to encode
        let mut state = 1u32;
        let mut noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        for limit in [10_000, 24_000, 48_000, 72_000, 200_000] {
            let format = Format::for_bandwidth(Some(limit));
            let mut encoder = FrameEncoder::new(format, 1.0).unwrap();
            for _ in 0..20 {
                let pcm: Vec<u8> = (0..format.pcm_bytes()).map(|_| noise()).collect();
                assert!(encoder.encode(&pcm, 1.0).unwrap().len() <= format.max_bytes);
            }
        }
    }
}
