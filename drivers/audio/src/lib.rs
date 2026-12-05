//! # exo_audio_drivers — Ring 3 hardware audio drivers for Exo-OS
//!
//! Compliant with `SPEC-AUDIO-STRATA.md`:
//! - Intel HDA (High Definition Audio, PCI 0x04:0x03)
//! - VirtIO Sound (VirtIO Device ID 25)
//! - Dummy audio (Sound-optional silent fallback)
//! - Pure integer PCM synthesis (#![no_std], SRV-02)

#![no_std]

pub mod dummy;
pub mod hda;
pub mod synth;
pub mod virtio_sound;

pub use dummy::DummyAudioDevice;
pub use hda::HdaDriver;
pub use virtio_sound::VirtioSoundDriver;

pub use exo_os_drivers::{AudioDevice, AudioError, DeviceHandle, DeviceInfo, DriverError, ExoDriver};
