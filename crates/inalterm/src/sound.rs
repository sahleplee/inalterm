//! Soft synthesized notification sounds for agents (done, waiting for approval, error) and terminal bells.
//!
//! Uses Windows' built-in `PlaySoundW` (`SND_MEMORY | SND_ASYNC`) with tiny PCM WAV buffers generated once in memory
//! (and `MessageBeep` for the `"system"` preset), so no external audio files or extra crates are required.

use std::sync::OnceLock;

/// What happened in the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    /// An agent finished successfully (OSC 7501 `done`).
    Done,
    /// An agent is waiting for user input or approval (OSC 7501 `blocked`).
    Waiting,
    /// An agent ended with an error (OSC 7501 `error`).
    Error,
    /// Terminal bell or desktop notification (BEL / OSC 9 / 777 / 99).
    Notify,
}

/// Plays a notification sound for `cue` using the chosen `preset` (`"off"`, `"chime"`, `"ping"`, `"bell"`, `"system"`).
pub fn play(preset: &str, cue: Cue) {
    if preset.eq_ignore_ascii_case("off") || preset.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        if preset.eq_ignore_ascii_case("system") {
            play_system(cue);
            return;
        }
        let wav = cached_wav(preset, cue);
        play_wav_async(wav);
    }
    #[cfg(not(windows))]
    {
        let _ = cue;
    }
}

#[cfg(windows)]
fn play_system(cue: Cue) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC};
    use windows::core::w;
    let alias = match cue {
        Cue::Done | Cue::Notify => w!("SystemNotification"),
        Cue::Waiting => w!("SystemAsterisk"),
        Cue::Error => w!("SystemExclamation"),
    };
    unsafe {
        let _ = PlaySoundW(alias, None, SND_ALIAS | SND_ASYNC);
    }
}

#[cfg(windows)]
fn play_wav_async(wav: &'static [u8]) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;
    // SAFETY: `wav` is `'static` (lives inside a `OnceLock`) and contains a complete PCM WAV buffer,
    // so `PlaySoundW` with `SND_MEMORY | SND_ASYNC` can safely read it from the OS audio thread.
    unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Returns a `'static` WAV buffer for `(preset, cue)`, synthesized once on first use.
#[cfg(windows)]
fn cached_wav(preset: &str, cue: Cue) -> &'static [u8] {
    match (preset, cue) {
        ("ping", Cue::Done) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(1174.66, 0.0, 0.22, 0.28, 0.15)]))
        }
        ("ping", Cue::Waiting) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(987.77, 0.0, 0.24, 0.28, 0.15)]))
        }
        ("ping", Cue::Error) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(587.33, 0.0, 0.24, 0.28, 0.12)]))
        }
        ("ping", Cue::Notify) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(1046.50, 0.0, 0.20, 0.26, 0.15)]))
        }
        ("bell", Cue::Done) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(880.0, 0.0, 0.30, 0.24, 0.45), (1760.0, 0.0, 0.22, 0.10, 0.2)]))
        }
        ("bell", Cue::Waiting) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(784.0, 0.0, 0.16, 0.22, 0.4), (1046.5, 0.11, 0.24, 0.24, 0.4)]))
        }
        ("bell", Cue::Error) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(523.25, 0.0, 0.28, 0.26, 0.35), (440.0, 0.0, 0.28, 0.14, 0.2)]))
        }
        ("bell", Cue::Notify) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            W.get_or_init(|| synthesize(&[(880.0, 0.0, 0.26, 0.22, 0.4)]))
        }
        // Default: "chime"
        (_, Cue::Done) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            // Soft rising two-note chime: C6 -> E6
            W.get_or_init(|| synthesize(&[(1046.50, 0.0, 0.18, 0.22, 0.2), (1318.51, 0.09, 0.26, 0.26, 0.2)]))
        }
        (_, Cue::Waiting) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            // Gentle double nudge: G5 -> B5
            W.get_or_init(|| synthesize(&[(783.99, 0.0, 0.15, 0.24, 0.22), (987.77, 0.12, 0.22, 0.24, 0.22)]))
        }
        (_, Cue::Error) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            // Soft descending two-note tone: E5 -> C5
            W.get_or_init(|| synthesize(&[(659.25, 0.0, 0.16, 0.24, 0.18), (523.25, 0.10, 0.24, 0.24, 0.18)]))
        }
        (_, Cue::Notify) => {
            static W: OnceLock<Vec<u8>> = OnceLock::new();
            // Clean single chime: A5
            W.get_or_init(|| synthesize(&[(880.0, 0.0, 0.22, 0.24, 0.22)]))
        }
    }
}

/// Synthesizes a 44.1 kHz 16-bit mono PCM WAV buffer from a list of notes:
/// `(freq_hz, start_sec, duration_sec, gain, overtone_mix)`.
pub(crate) fn synthesize(notes: &[(f32, f32, f32, f32, f32)]) -> Vec<u8> {
    const SAMPLE_RATE: u32 = 44_100;
    let total_sec = notes.iter().map(|n| n.1 + n.2).fold(0.0f32, f32::max);
    let num_samples = (total_sec * SAMPLE_RATE as f32).ceil() as usize;
    let mut pcm = vec![0.0f32; num_samples];

    for &(freq, start, dur, gain, overtone) in notes {
        let s0 = (start * SAMPLE_RATE as f32) as usize;
        let len = (dur * SAMPLE_RATE as f32) as usize;
        let attack = (0.008 * SAMPLE_RATE as f32).max(1.0);
        for i in 0..len {
            let idx = s0 + i;
            if idx >= num_samples {
                break;
            }
            let t = i as f32 / SAMPLE_RATE as f32;
            let env_in = (i as f32 / attack).min(1.0);
            let env_out = (-t * (5.5 / dur.max(0.05))).exp();
            let env = env_in * env_out;
            let base = (std::f32::consts::TAU * freq * t).sin();
            let harm = (std::f32::consts::TAU * freq * 2.0 * t).sin();
            pcm[idx] += (base + overtone * harm) * gain * env;
        }
    }

    let data_bytes = (num_samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in pcm {
        let s = (sample.clamp(-0.98, 0.98) * i16::MAX as f32) as i16;
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_valid() {
        let wav = synthesize(&[(880.0, 0.0, 0.1, 0.25, 0.2)]);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        assert!(wav.len() > 44);
    }
}
