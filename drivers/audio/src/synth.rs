//! exo-audio-drivers — Pure integer PCM synthesis (`#![no_std]`, SRV-02)
//!
//! Specification compliant with `SPEC-AUDIO-STRATA.md`:
//! - Format: PCM 44100 Hz, signed 16-bit, Stereo (2 channels L+R).
//! - No floating-point or SIMD instructions: integer arithmetic and 256-point sine table.

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: u8 = 2;

/// Precomputed full sine cycle lookup table (256 points, nominal amplitude 14000).
pub const SINE_TABLE_256: [i16; 256] = [
    0, 343, 686, 1029, 1372, 1713, 2054, 2393, 2731, 3067, 3401, 3733, 4063, 4391, 4716, 5038,
    5357, 5673, 5985, 6294, 6599, 6900, 7197, 7489, 7777, 8061, 8339, 8613, 8881, 9144, 9401, 9653,
    9899, 10139, 10373, 10600, 10822, 11036, 11244, 11446, 11640, 11827, 12008, 12181, 12346, 12505,
    12655, 12798, 12934, 13061, 13181, 13293, 13397, 13492, 13580, 13659, 13730, 13793, 13848, 13894,
    13932, 13962, 13983, 13995, 14000, 13995, 13983, 13962, 13932, 13894, 13848, 13793, 13730, 13659,
    13580, 13492, 13397, 13293, 13181, 13061, 12934, 12798, 12655, 12505, 12346, 12181, 12008, 11827,
    11640, 11446, 11244, 11036, 10822, 10600, 10373, 10139, 9899, 9653, 9401, 9144, 8881, 8613,
    8339, 8061, 7777, 7489, 7197, 6900, 6599, 6294, 5985, 5673, 5357, 5038, 4716, 4391, 4063,
    3733, 3401, 3067, 2731, 2393, 2054, 1713, 1372, 1029, 686, 343, 0, -343, -686, -1029,
    -1372, -1713, -2054, -2393, -2731, -3067, -3401, -3733, -4063, -4391, -4716, -5038, -5357, -5673,
    -5985, -6294, -6599, -6900, -7197, -7489, -7777, -8061, -8339, -8613, -8881, -9144, -9401, -9653,
    -9899, -10139, -10373, -10600, -10822, -11036, -11244, -11446, -11640, -11827, -12008, -12181, -12346,
    -12505, -12655, -12798, -12934, -13061, -13181, -13293, -13397, -13492, -13580, -13659, -13730, -13793,
    -13848, -13894, -13932, -13962, -13983, -13995, -14000, -13995, -13983, -13962, -13932, -13894, -13848,
    -13793, -13730, -13659, -13580, -13492, -13397, -13293, -13181, -13061, -12934, -12798, -12655, -12505,
    -12346, -12181, -12008, -11827, -11640, -11446, -11244, -11036, -10822, -10600, -10373, -10139, -9899,
    -9653, -9401, -9144, -8881, -8613, -8339, -8061, -7777, -7489, -7197, -6900, -6599, -6294, -5985,
    -5673, -5357, -5038, -4716, -4391, -4063, -3733, -3401, -3067, -2731, -2393, -2054,
    -1713, -1372, -1029, -686, -343,
];

/// Samples the sine wave via direct integer lookup (u32 phase: `[0..2^32 - 1]`).
#[inline(always)]
pub fn sample_sine(phase: u32) -> i16 {
    let idx = (phase >> 24) as usize;
    SINE_TABLE_256[idx & 0xFF]
}

/// Computes the playback duration in milliseconds for `samples_count` stereo `i16` samples.
#[inline]
pub const fn duration_ms_for_samples(samples_count: usize) -> u64 {
    let frames = (samples_count / 2) as u64;
    if frames == 0 {
        0
    } else {
        frames.saturating_mul(1_000).div_ceil(SAMPLE_RATE as u64)
    }
}

/// Synthesizes a beep sound (terminal bell) with an anti-click envelope (5 ms fade-in, 20 ms fade-out).
///
/// Returns the total number of `i16` samples written (`frames * 2` channels).
pub fn synthesize_beep(freq_hz: u32, dur_ms: u32, out: &mut [i16]) -> usize {
    if freq_hz == 0 || dur_ms == 0 {
        return 0;
    }
    let n_frames = ((SAMPLE_RATE as u64 * dur_ms as u64) / 1000) as usize;
    let max_frames = out.len() / 2;
    let frames = n_frames.min(max_frames);

    if frames == 0 {
        return 0;
    }

    let phase_step = (((freq_hz as u64) << 32) / SAMPLE_RATE as u64) as u32;
    let fade_in_frames = ((SAMPLE_RATE as u64 * 5) / 1000) as usize; // 5 ms
    let fade_out_frames = ((SAMPLE_RATE as u64 * 20) / 1000) as usize; // 20 ms

    let mut phase = 0u32;
    for i in 0..frames {
        let raw = sample_sine(phase) as i32;
        phase = phase.wrapping_add(phase_step);

        // Q15 integer envelope factor (0..32768)
        let env_in = if i < fade_in_frames && fade_in_frames > 0 {
            ((i as u64 * 32768) / fade_in_frames as u64) as i32
        } else {
            32768
        };

        let env_out = if i >= frames.saturating_sub(fade_out_frames) && fade_out_frames > 0 {
            let rem = frames.saturating_sub(i);
            ((rem as u64 * 32768) / fade_out_frames as u64) as i32
        } else {
            32768
        };

        let env = (env_in * env_out) >> 15;
        let s = ((raw * env) >> 15) as i16;

        out[i * 2] = s;
        out[i * 2 + 1] = s;
    }

    frames * 2
}

/// Synthesizes the boot chime:
/// - G4 (392 Hz) for 200 ms (10 ms fade-in, 190 ms fade-out)
/// - 50 ms silence
/// - C5 (523 Hz) for 300 ms (quadratic fade-out)
pub fn synthesize_boot_chime(out: &mut [i16]) -> usize {
    let g4_frames = ((SAMPLE_RATE as u64 * 200) / 1000) as usize; // 8820 frames
    let silence_frames = ((SAMPLE_RATE as u64 * 50) / 1000) as usize; // 2205 frames
    let c5_frames = ((SAMPLE_RATE as u64 * 300) / 1000) as usize; // 13230 frames

    let total_frames = g4_frames + silence_frames + c5_frames;
    let max_frames = out.len() / 2;
    let frames = total_frames.min(max_frames);
    if frames == 0 {
        return 0;
    }

    let mut cursor = 0usize;

    // 1. Note G4 (392 Hz, 200 ms)
    let g4_phase_step = (((392u64) << 32) / SAMPLE_RATE as u64) as u32;
    let mut phase = 0u32;
    let g4_limit = g4_frames.min(frames);
    let attack_frames = ((SAMPLE_RATE as u64 * 10) / 1000) as usize; // 10 ms
    for i in 0..g4_limit {
        let raw = sample_sine(phase) as i32;
        phase = phase.wrapping_add(g4_phase_step);

        let env = if i < attack_frames && attack_frames > 0 {
            ((i as u64 * 32768) / attack_frames as u64) as i32
        } else {
            let decay = g4_frames.saturating_sub(i);
            let rem_frames = g4_frames.saturating_sub(attack_frames);
            if rem_frames > 0 {
                ((decay as u64 * 32768) / rem_frames as u64) as i32
            } else {
                0
            }
        };

        let s = ((raw * env) >> 15) as i16;
        out[cursor * 2] = s;
        out[cursor * 2 + 1] = s;
        cursor += 1;
    }

    // 2. Silence (50 ms)
    let silence_limit = (g4_frames + silence_frames).min(frames);
    while cursor < silence_limit {
        out[cursor * 2] = 0;
        out[cursor * 2 + 1] = 0;
        cursor += 1;
    }

    // 3. Note C5 (523 Hz, 300 ms with quadratic fade-out)
    let c5_phase_step = (((523u64) << 32) / SAMPLE_RATE as u64) as u32;
    phase = 0;
    let c5_limit = (g4_frames + silence_frames + c5_frames).min(frames);
    let c5_count = c5_frames;
    let mut i = 0usize;
    while cursor < c5_limit {
        let raw = sample_sine(phase) as i32;
        phase = phase.wrapping_add(c5_phase_step);

        // Quadratic fade-out in Q15: env = 1.0 - (i/N)^2
        let frac_q15 = if c5_count > 0 {
            ((i as u64 * 32768) / c5_count as u64) as i32
        } else {
            32768
        };
        let frac_sq = (frac_q15 * frac_q15) >> 15;
        let env = (32768 - frac_sq).max(0);

        let s = ((raw * env) >> 15) as i16;
        out[cursor * 2] = s;
        out[cursor * 2 + 1] = s;
        cursor += 1;
        i += 1;
    }

    cursor * 2
}

/// Synthesizes the security alert:
/// - 200 Hz with controlled harmonic saturation (soft clipping at 12000) and
///   5 ms fade-in / 20 ms fade-out anti-click envelope, bounded to `out`.
pub fn synthesize_security_alert(out: &mut [i16]) -> usize {
    let n_frames = ((SAMPLE_RATE as u64 * 740) / 1000) as usize; // Fits inside 128 KiB HDA DMA buffer
    let max_frames = out.len() / 2;
    let frames = n_frames.min(max_frames);
    if frames == 0 {
        return 0;
    }

    let phase_step = (((200u64) << 32) / SAMPLE_RATE as u64) as u32;
    let fade_in_frames = ((SAMPLE_RATE as u64 * 5) / 1000) as usize;
    let fade_out_frames = ((SAMPLE_RATE as u64 * 20) / 1000) as usize;
    let mut phase = 0u32;

    for i in 0..frames {
        let raw = sample_sine(phase) as i32;
        phase = phase.wrapping_add(phase_step);

        let env_in = if i < fade_in_frames && fade_in_frames > 0 {
            ((i as u64 * 32768) / fade_in_frames as u64) as i32
        } else {
            32768
        };
        let env_out = if i >= frames.saturating_sub(fade_out_frames) && fade_out_frames > 0 {
            let rem = frames.saturating_sub(i);
            ((rem as u64 * 32768) / fade_out_frames as u64) as i32
        } else {
            32768
        };
        let env = (env_in * env_out) >> 15;

        // Mild saturation: 1.4x amplification then clamp to 12000, shaped by envelope.
        let amplified = (raw * 14) / 10;
        let clamped = amplified.clamp(-12000, 12000);
        let shaped = ((clamped * env) >> 15) as i16;

        out[i * 2] = shaped;
        out[i * 2 + 1] = shaped;
    }

    frames * 2
}
