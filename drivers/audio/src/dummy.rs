//! Silent audio driver (Dummy / Sound-Optional Fallback)
//!
//! Compliant with `SPEC-AUDIO-STRATA.md` §6:
//! "If audio_server is absent or in error, no component panics.
//!  The system is sound-optional: it operates silently if no
//!  audio hardware is detected."

use exo_os_drivers::{AudioDevice, AudioError};

pub struct DummyAudioDevice;

impl DummyAudioDevice {
    pub const fn new() -> Self {
        Self
    }
}

impl AudioDevice for DummyAudioDevice {
    fn play_pcm(&self, _data: &[i16], _rate: u32, _channels: u8) -> Result<(), AudioError> {
        // Silent fallback with no allocation and no error
        Ok(())
    }

    fn stop(&self) {}
}
