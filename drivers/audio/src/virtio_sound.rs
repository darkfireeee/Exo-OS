//! Ring 3 VirtIO Sound (Device ID 25) driver placeholder for Exo-OS
//!
//! VirtIO v1.2 Sound requires Control (0), Event (1), and TX (2) PCI virtqueue
//! transport negotiation. Until real virtqueue submission is implemented, this
//! driver refuses `attach()` and `play_pcm()` honestly instead of returning a
//! false-positive `Ok(())` without hardware output, allowing `audio_server` to
//! fall back explicitly to `DummyAudioDevice` (sound-optional mode).

use exo_os_drivers::{
    AudioDevice, AudioError, DeviceHandle, DeviceInfo, DeviceMatch, DriverError, ExoDriver,
    IrqResult, ProbeResult,
};

pub const VIRTIO_SOUND_DEVICE_ID: u16 = 0x1059;
pub const VIRTIO_VENDOR_ID: u16 = 0x1AF4;

// VirtIO Sound Message Types
pub const VIRTIO_SND_R_PCM_SET_PARAMS: u32 = 0x0101;
pub const VIRTIO_SND_R_PCM_PREPARE: u32 = 0x0102;
pub const VIRTIO_SND_R_PCM_START: u32 = 0x0104;
pub const VIRTIO_SND_R_PCM_STOP: u32 = 0x0105;

// Status
pub const VIRTIO_SND_S_OK: u32 = 0x8000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VirtioSoundHdr {
    pub code: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VirtioSoundPcmXfer {
    pub stream_id: u32,
}

pub struct VirtioSoundDriver {
    pub handle: Option<DeviceHandle>,
}

// SAFETY: `VirtioSoundDriver` never retains an attached MMIO mapping (`attach()` always returns
// an error until VirtIO Sound virtqueue transport is implemented) and is only held by the
// single-threaded `audio_server`.
unsafe impl Send for VirtioSoundDriver {}
// SAFETY: Shared references to `VirtioSoundDriver` perform no interior mutation or MMIO access.
unsafe impl Sync for VirtioSoundDriver {}

impl Default for VirtioSoundDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioSoundDriver {
    pub const fn new() -> Self {
        Self { handle: None }
    }
}

impl ExoDriver for VirtioSoundDriver {
    fn supported_ids() -> &'static [DeviceMatch] {
        static IDS: [DeviceMatch; 1] = [DeviceMatch::Exact {
            vendor: VIRTIO_VENDOR_ID,
            device: VIRTIO_SOUND_DEVICE_ID,
        }];
        &IDS
    }

    fn probe(&self, info: &DeviceInfo) -> ProbeResult {
        if info.vendor_id == VIRTIO_VENDOR_ID && info.device_id == VIRTIO_SOUND_DEVICE_ID {
            ProbeResult::Maybe
        } else {
            ProbeResult::No
        }
    }

    fn attach(&mut self, _handle: DeviceHandle) -> Result<(), DriverError> {
        // Honest refusal until VirtIO v1.2 control/TX virtqueue transport is implemented.
        Err(DriverError::InvalidConfiguration)
    }

    fn handle_irq(&mut self, _irq: u8) -> IrqResult {
        IrqResult::NotMine
    }

    fn detach(&mut self) {
        self.handle = None;
    }
}

impl AudioDevice for VirtioSoundDriver {
    fn play_pcm(&self, _data: &[i16], _rate: u32, _channels: u8) -> Result<(), AudioError> {
        Err(AudioError::HwError)
    }

    fn stop(&self) {}
}
