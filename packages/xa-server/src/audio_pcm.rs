//! Canonical PCM normalization for bidirectional skill audio sessions.
//!
//! The speaker protocol may carry raw device capture formats (for example 4-channel
//! S32_LE microphone arrays). Skills only ever receive canonical 16 kHz mono S16_LE
//! frames, so the conversion lives on the server side of the existing uplink bus.

pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Decode interleaved multi-channel PCM into per-channel normalized `f32` vectors.
fn decode_channels(
    payload: &[u8],
    channels: u8,
    format: &str,
    s32_shift: u8,
) -> Option<Vec<Vec<f32>>> {
    if payload.is_empty() || channels == 0 {
        return None;
    }
    let channels = channels as usize;
    let format_upper = format.to_ascii_uppercase();
    let bytes_per_sample = match format_upper.as_str() {
        "U8" => 1usize,
        "S16_LE" | "S16_BE" => 2,
        "S32_LE" | "FLOAT_LE" => 4,
        _ => return None,
    };
    let frame_bytes = bytes_per_sample * channels;
    let usable = payload.len() - (payload.len() % frame_bytes);
    if usable == 0 {
        return None;
    }
    let frames = usable / frame_bytes;
    let mut ch_samples: Vec<Vec<f32>> = vec![Vec::with_capacity(frames); channels];
    for frame in 0..frames {
        let base = frame * frame_bytes;
        for (ch, samples) in ch_samples.iter_mut().enumerate() {
            let offset = base + ch * bytes_per_sample;
            let value = match format_upper.as_str() {
                "U8" => (payload[offset] as f32 - 128.0) / 128.0,
                "S16_LE" => {
                    i16::from_le_bytes([payload[offset], payload[offset + 1]]) as f32 / 32768.0
                }
                "S16_BE" => {
                    i16::from_be_bytes([payload[offset], payload[offset + 1]]) as f32 / 32768.0
                }
                "S32_LE" => {
                    let raw = i32::from_le_bytes([
                        payload[offset],
                        payload[offset + 1],
                        payload[offset + 2],
                        payload[offset + 3],
                    ]);
                    if s32_shift > 0 {
                        let shift = s32_shift.min(24) as u32;
                        ((raw >> shift) as f32 / 32768.0).clamp(-1.0, 1.0)
                    } else {
                        raw as f32 / 2_147_483_648.0
                    }
                }
                "FLOAT_LE" => f32::from_le_bytes([
                    payload[offset],
                    payload[offset + 1],
                    payload[offset + 2],
                    payload[offset + 3],
                ]),
                _ => 0.0,
            };
            samples.push(value);
        }
    }
    Some(ch_samples)
}

/// Decode a canonical echo-referenced uplink chunk (`16 kHz`, `2ch`, `S16_LE`,
/// channel 0 = mic, channel 1 = hardware-synchronized playback reference) into
/// normalized `f32` (`[-1.0, 1.0]`) vectors for server-side AEC3.
///
/// No resampling is performed here: non-canonical echo-referenced streams are
/// rejected at stream start rather than fed through linear resampling.
pub fn decode_canonical_echo_ref_pair(payload: &[u8]) -> Option<(Vec<f32>, Vec<f32>)> {
    const FRAME_BYTES: usize = 4; // 2ch * 2 bytes (S16_LE)
    let usable = payload.len() - (payload.len() % FRAME_BYTES);
    if usable == 0 {
        return None;
    }
    let frames = usable / FRAME_BYTES;
    let mut mic = Vec::with_capacity(frames);
    let mut reference = Vec::with_capacity(frames);
    for frame in payload[..usable].chunks_exact(FRAME_BYTES) {
        let m = i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.0;
        let r = i16::from_le_bytes([frame[2], frame[3]]) as f32 / 32768.0;
        mic.push(m);
        reference.push(r);
    }
    Some((mic, reference))
}

/// Convert a single normalized `f32` channel (`[-1.0, 1.0]`) to `S16_LE` PCM
/// with optional gain in dB (clamped to `[-24, 48]`).
pub fn f32_channel_to_s16_le(samples: &[f32], gain_db: i8) -> Vec<u8> {
    let gain = 10.0f32.powf(f32::from(gain_db.clamp(-24, 48)) / 20.0);
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        let s16 = (sample * gain * 32768.0).clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    out
}

/// Extract only `channel` as canonical 16 kHz mono `S16_LE` (with optional gain
/// compensation). Used when a stream carries a playback reference channel but
/// server-side AEC is unavailable, guaranteeing the playback reference is never
/// mixed into the microphone audio.
pub fn extract_single_channel_s16_16k(
    payload: &[u8],
    sample_rate: u32,
    channels: u8,
    format: &str,
    s32_shift: u8,
    channel: u8,
    gain_db: i8,
) -> Vec<u8> {
    if sample_rate == 0 || channel >= channels {
        return Vec::new();
    }
    let Some(mut ch_samples) = decode_channels(payload, channels, format, s32_shift) else {
        return Vec::new();
    };
    let mut mono = std::mem::take(&mut ch_samples[channel as usize]);
    if sample_rate != TARGET_SAMPLE_RATE && mono.len() > 1 {
        mono = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    }
    f32_channel_to_s16_le(&mono, gain_db)
}

/// Convert a PCM chunk from the speaker uplink format to 16 kHz mono S16_LE.
///
/// Supports S16_LE, S32_LE, U8 and FLOAT_LE. For multi-channel captures the first
/// three channels are combined with a small delay-and-sum beamformer (matching the
/// common microphone array layout where a later channel is a playback reference);
/// one/two channel inputs use channel 0.
pub fn normalize_to_s16_mono_16k(
    payload: &[u8],
    sample_rate: u32,
    channels: u8,
    format: &str,
    s32_shift: u8,
) -> Vec<u8> {
    if sample_rate == 0 {
        return Vec::new();
    }
    let Some(mut ch_samples) = decode_channels(payload, channels, format, s32_shift) else {
        return Vec::new();
    };
    let channels = ch_samples.len();

    let mut mono: Vec<f32> = match channels {
        1 => ch_samples.remove(0),
        ch if ch >= 3 => {
            let mic_channels = &ch_samples[..3];
            delay_and_sum(mic_channels)
        }
        _ => {
            let mut out = ch_samples[0].clone();
            for samples in &ch_samples[1..] {
                for (dst, src) in out.iter_mut().zip(samples.iter()) {
                    *dst = (*dst + *src) * 0.5;
                }
            }
            out
        }
    };
    if sample_rate != TARGET_SAMPLE_RATE && mono.len() > 1 {
        mono = resample_linear(&mono, sample_rate, TARGET_SAMPLE_RATE);
    }
    let mut out = Vec::with_capacity(mono.len() * 2);
    for sample in mono {
        let clamped = sample.clamp(-1.0, 1.0);
        let s16 = (clamped * 32768.0).clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    out
}

fn delay_and_sum(channels: &[Vec<f32>]) -> Vec<f32> {
    const MAX_LAG: usize = 3;
    let mut acc = channels[0].clone();
    let n = acc.len();
    if channels.len() == 1 || n <= MAX_LAG * 2 + 1 {
        return acc;
    }
    let mut contributors = 1.0f32;
    for sig in &channels[1..] {
        let mut best_lag: isize = 0;
        let mut best_corr = f32::NEG_INFINITY;
        for lag in -(MAX_LAG as isize)..=(MAX_LAG as isize) {
            let mut corr = 0.0f32;
            if lag >= 0 {
                let lag = lag as usize;
                for i in 0..n - lag {
                    corr += channels[0][i] * sig[i + lag];
                }
            } else {
                let k = (-lag) as usize;
                for i in 0..n - k {
                    corr += channels[0][i + k] * sig[i];
                }
            }
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
        }
        if best_lag >= 0 {
            let lag = best_lag as usize;
            for i in 0..n - lag {
                acc[i] += sig[i + lag];
            }
            let tail = if n > 0 { sig[n - 1] } else { 0.0 };
            for item in acc.iter_mut().skip(n - lag) {
                *item += tail;
            }
        } else {
            let k = (-best_lag) as usize;
            let first = if n > 1 { sig[0] } else { 0.0 };
            for i in k..n {
                acc[i] += sig[i - k];
            }
            for item in acc.iter_mut().take(k) {
                *item += first;
            }
        }
        contributors += 1.0;
    }
    for sample in &mut acc {
        *sample /= contributors;
    }
    acc
}

fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    let out_len = ((input.len() as u64 * to_rate as u64) / from_rate as u64).max(1) as usize;
    let mut out = Vec::with_capacity(out_len);
    let ratio = from_rate as f64 / to_rate as f64;
    for index in 0..out_len {
        let pos = index as f64 * ratio;
        let left = pos.floor() as usize;
        let frac = (pos - left as f64) as f32;
        let a = input.get(left).copied().unwrap_or(0.0);
        let b = input.get(left + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_through_canonical_s16_mono() {
        let input: Vec<u8> = [0i16, 1000, -1000, 32767]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let out = normalize_to_s16_mono_16k(&input, 16_000, 1, "S16_LE", 0);
        assert_eq!(out, input);
    }

    #[test]
    fn converts_s32_shift_and_mixes_channels() {
        // 2-channel S32_LE, value 16384 << 16 in ch0 and 0 in ch1 -> average = 0.25
        let mut input = Vec::new();
        for _ in 0..4 {
            input.extend_from_slice(&(16384i32 << 16).to_le_bytes());
            input.extend_from_slice(&0i32.to_le_bytes());
        }
        let out = normalize_to_s16_mono_16k(&input, 16_000, 22, "S32_LE", 16);
        assert!(out.is_empty());
        let out = normalize_to_s16_mono_16k(&input, 16_000, 2, "S32_LE", 16);
        assert_eq!(out.len(), 4 * 2);
        let sample = i16::from_le_bytes([out[0], out[1]]);
        assert!((sample as i32 - 8192).abs() <= 2);
    }

    #[test]
    fn converts_48k_stereo_to_16k_mono_length() {
        let frames = 480usize;
        let mut input = Vec::with_capacity(frames * 2 * 2);
        for _ in 0..frames {
            input.extend_from_slice(&100i16.to_le_bytes());
            input.extend_from_slice(&100i16.to_le_bytes());
        }
        let out = normalize_to_s16_mono_16k(&input, 48_000, 2, "S16_LE", 4);
        assert_eq!(out.len(), 160 * 2);
    }

    #[test]
    fn four_channel_array_uses_first_three_mics() {
        // ch0..ch2 carry identical signal; ch3 is a loud playback reference and must be ignored.
        let mut input = Vec::new();
        for _ in 0..8 {
            for ch in 0..4 {
                let value: i32 = if ch == 3 { 1_000_000 } else { 100 << 16 };
                input.extend_from_slice(&value.to_le_bytes());
            }
        }
        let out = normalize_to_s16_mono_16k(&input, 16_000, 4, "S32_LE", 16);
        let sample = i16::from_le_bytes([out[0], out[1]]);
        assert!((sample as i32 - 100).abs() <= 2);
    }

    #[test]
    fn decodes_canonical_echo_ref_pair() {
        assert!(decode_canonical_echo_ref_pair(&[]).is_none());
        assert!(decode_canonical_echo_ref_pair(&[1, 2, 3]).is_none());
        let mut input = Vec::new();
        for i in 0..4i16 {
            input.extend_from_slice(&(i * 1000).to_le_bytes());
            input.extend_from_slice(&(-i * 2000).to_le_bytes());
        }
        let (mic, reference) = decode_canonical_echo_ref_pair(&input).unwrap();
        assert_eq!(mic.len(), 4);
        assert_eq!(reference.len(), 4);
        assert!((mic[2] - 2000.0 / 32768.0).abs() < 1e-6);
        assert!((reference[2] + 4000.0 / 32768.0).abs() < 1e-6);
    }

    #[test]
    fn extract_single_channel_excludes_reference_and_applies_gain() {
        // ch0 = quiet mic (100), ch1 = loud playback reference (30000).
        // Extracting ch0 with +6 dB (~2x) must exclude ch1 completely.
        let mut input = Vec::new();
        for _ in 0..4 {
            input.extend_from_slice(&100i16.to_le_bytes());
            input.extend_from_slice(&30_000i16.to_le_bytes());
        }
        assert!(extract_single_channel_s16_16k(&input, 16_000, 2, "S16_LE", 0, 2, 0).is_empty());
        let out = extract_single_channel_s16_16k(&input, 16_000, 2, "S16_LE", 0, 0, 6);
        assert_eq!(out.len(), 8);
        let sample = i16::from_le_bytes([out[0], out[1]]);
        assert!((sample - 200).abs() <= 2, "unexpected mic sample: {sample}");
    }
}
