#![no_std]

//! # exo-audio-server — Stratum 1 System Audio Server (Endpoint `16`)
//!
//! Mediates system boot chimes, terminal bells, and ExoShield security alerts over
//! Intel HDA hardware (or explicit sound-optional fallback) without heap allocation
//! or re-entrant `UnsafeCell` aliasing.

pub mod protocol;

use exo_audio_drivers::{synth, AudioError};
use exo_syscall_abi as syscall;
use protocol::{
    reply_error, reply_ok, validate_reply_endpoint, AUDIO_MSG_HEARTBEAT, AUDIO_MSG_STATS,
    AUDIO_REQ_MIN_HEADER_SIZE, AUDIO_REQ_ONE_ARG_SIZE, AUDIO_REQ_TWO_ARG_SIZE, MAX_BEEP_DUR_MS,
    MAX_BEEP_FREQ_HZ, MIN_BEEP_DUR_MS, MIN_BEEP_FREQ_HZ, SERVER_ENDPOINT_ID,
};

/// PCM synthesis buffer (`65536` `i16` samples = `128 KiB` = ~743 ms of 44.1 kHz stereo).
pub const PCM_BUFFER_LEN: usize = 65_536;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioBackendKind {
    Dummy = 0,
    Hda = 1,
    Virtio = 2,
}

/// Kernel/hardware abstraction so `AudioService` is 100% testable on host without UB.
pub trait AudioOps {
    fn play_pcm(&mut self, samples: &[i16], rate: u32, channels: u8) -> Result<(), AudioError>;
    fn stop(&mut self);
    fn backend_kind(&self) -> AudioBackendKind;
    fn peer_class(&self, pid: u32) -> u8;
    fn peer_restrictions(&self, pid: u32) -> u32;
    fn monotonic_ms(&self) -> u64;
}

#[derive(Clone, Copy, Debug)]
pub struct DispatchOutcome {
    pub reply: syscall::AudioReply,
    pub reply_target: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioStatsSnapshot {
    pub backend: AudioBackendKind,
    pub security_alert_active: bool,
    pub sounds_played: u32,
    pub beeps_played: u32,
    pub stops: u32,
    pub hw_errors: u32,
    pub denied_requests: u32,
}

/// Returns `true` iff `(sender_pid, sender_class)` is a Stratum 1 supervisor (`init_server` / `exo_shield`).
#[inline]
pub const fn is_supervisor(sender_pid: u32, sender_class: u8) -> bool {
    sender_pid == 1
        || matches!(
            sender_class,
            syscall::SVC_INIT_SERVER | syscall::SVC_EXO_SHIELD
        )
}

/// Returns `true` iff caller may trigger or interrupt security alerts (`InitServer`, `ExoShield`, `AudioServer`).
#[inline]
pub const fn is_security_alert_caller(sender_pid: u32, sender_class: u8) -> bool {
    is_supervisor(sender_pid, sender_class) || sender_class == syscall::SVC_AUDIO_SERVER
}

/// Returns `true` iff caller may play the boot completion chime (`InitServer`, `ExoShield`, `ExoCompositor`, `Exosh`, `AudioServer`).
#[inline]
pub const fn is_boot_chime_caller(sender_pid: u32, sender_class: u8) -> bool {
    is_security_alert_caller(sender_pid, sender_class)
        || matches!(
            sender_class,
            syscall::SVC_EXO_COMPOSITOR | syscall::SVC_EXOSH
        )
}

/// Returns `true` iff caller is authorized for terminal beeps and non-alert stops.
#[inline]
pub const fn is_audio_client_caller(sender_pid: u32, sender_class: u8) -> bool {
    is_boot_chime_caller(sender_pid, sender_class) || sender_class == syscall::SVC_TTY_SERVER
}

#[inline]
fn audio_error_to_errno(err: AudioError) -> i64 {
    match err {
        AudioError::BufferFull | AudioError::DeviceBusy => syscall::EBUSY,
        AudioError::FormatUnsupported => syscall::EINVAL,
        AudioError::HwError => syscall::EIO,
    }
}

/// Self-contained audio synthesis & policy state (owns `pcm_buffer`, strictly single-owner).
pub struct AudioService {
    pcm_buffer: [i16; PCM_BUFFER_LEN],
    security_alert_until_ms: u64,
    sounds_played: u32,
    beeps_played: u32,
    stops: u32,
    hw_errors: u32,
    denied_requests: u32,
}

impl Default for AudioService {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioService {
    pub const fn new() -> Self {
        Self {
            pcm_buffer: [0i16; PCM_BUFFER_LEN],
            security_alert_until_ms: 0,
            sounds_played: 0,
            beeps_played: 0,
            stops: 0,
            hw_errors: 0,
            denied_requests: 0,
        }
    }

    pub fn record_denied(&mut self) {
        self.denied_requests = self.denied_requests.saturating_add(1);
    }

    #[inline]
    pub fn is_security_alert_active(&self, now_ms: u64) -> bool {
        self.security_alert_until_ms != 0 && now_ms < self.security_alert_until_ms
    }

    pub fn stats_snapshot<O: AudioOps>(&self, ops: &O) -> AudioStatsSnapshot {
        AudioStatsSnapshot {
            backend: ops.backend_kind(),
            security_alert_active: self.is_security_alert_active(ops.monotonic_ms()),
            sounds_played: self.sounds_played,
            beeps_played: self.beeps_played,
            stops: self.stops,
            hw_errors: self.hw_errors,
            denied_requests: self.denied_requests,
        }
    }

    fn handle_play_sound<O: AudioOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        sound_id: u32,
    ) -> syscall::AudioReply {
        let now_ms = ops.monotonic_ms();
        let is_alert_priv = is_security_alert_caller(sender_pid, sender_class);

        let samples_count = match sound_id {
            syscall::AUDIO_SOUND_BOOT_COMPLETE => {
                if !is_boot_chime_caller(sender_pid, sender_class) {
                    self.record_denied();
                    return reply_error(syscall::EPERM);
                }
                if self.is_security_alert_active(now_ms) && !is_alert_priv {
                    self.record_denied();
                    return reply_error(syscall::EBUSY);
                }
                synth::synthesize_boot_chime(&mut self.pcm_buffer)
            }
            syscall::AUDIO_SOUND_SECURITY_ALERT => {
                if !is_alert_priv {
                    self.record_denied();
                    return reply_error(syscall::EPERM);
                }
                synth::synthesize_security_alert(&mut self.pcm_buffer)
            }
            _ => {
                self.record_denied();
                return reply_error(syscall::EINVAL);
            }
        };

        if samples_count == 0 {
            return reply_error(syscall::EINVAL);
        }

        if let Err(err) = ops.play_pcm(
            &self.pcm_buffer[..samples_count],
            synth::SAMPLE_RATE,
            synth::CHANNELS,
        ) {
            self.hw_errors = self.hw_errors.saturating_add(1);
            return reply_error(audio_error_to_errno(err));
        }

        self.sounds_played = self.sounds_played.saturating_add(1);
        if sound_id == syscall::AUDIO_SOUND_SECURITY_ALERT {
            let dur_ms = synth::duration_ms_for_samples(samples_count);
            self.security_alert_until_ms = now_ms.saturating_add(dur_ms);
        } else if is_alert_priv {
            self.security_alert_until_ms = 0;
        }
        reply_ok()
    }

    fn handle_beep<O: AudioOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
        freq_hz: u32,
        dur_ms: u32,
    ) -> syscall::AudioReply {
        if !is_audio_client_caller(sender_pid, sender_class) {
            self.record_denied();
            return reply_error(syscall::EPERM);
        }
        if freq_hz == 0 || dur_ms == 0 {
            self.record_denied();
            return reply_error(syscall::EINVAL);
        }
        let now_ms = ops.monotonic_ms();
        if self.is_security_alert_active(now_ms)
            && !is_security_alert_caller(sender_pid, sender_class)
        {
            self.record_denied();
            return reply_error(syscall::EBUSY);
        }

        let freq = freq_hz.clamp(MIN_BEEP_FREQ_HZ, MAX_BEEP_FREQ_HZ);
        let dur = dur_ms.clamp(MIN_BEEP_DUR_MS, MAX_BEEP_DUR_MS);
        let samples_count = synth::synthesize_beep(freq, dur, &mut self.pcm_buffer);
        if samples_count == 0 {
            return reply_error(syscall::EINVAL);
        }

        if let Err(err) = ops.play_pcm(
            &self.pcm_buffer[..samples_count],
            synth::SAMPLE_RATE,
            synth::CHANNELS,
        ) {
            self.hw_errors = self.hw_errors.saturating_add(1);
            return reply_error(audio_error_to_errno(err));
        }

        self.beeps_played = self.beeps_played.saturating_add(1);
        reply_ok()
    }

    fn handle_stop<O: AudioOps>(
        &mut self,
        ops: &mut O,
        sender_pid: u32,
        sender_class: u8,
    ) -> syscall::AudioReply {
        if !is_audio_client_caller(sender_pid, sender_class) {
            self.record_denied();
            return reply_error(syscall::EPERM);
        }
        let now_ms = ops.monotonic_ms();
        let is_alert_priv = is_security_alert_caller(sender_pid, sender_class);
        if self.is_security_alert_active(now_ms) && !is_alert_priv {
            self.record_denied();
            return reply_error(syscall::EPERM);
        }

        ops.stop();
        if is_alert_priv {
            self.security_alert_until_ms = 0;
        }
        self.stops = self.stops.saturating_add(1);
        reply_ok()
    }

    fn handle_heartbeat<O: AudioOps>(&self, ops: &O, self_pid: u32) -> syscall::AudioReply {
        let mut reply = reply_ok();
        let total_plays = self.sounds_played.saturating_add(self.beeps_played);
        reply._reserved[0..4].copy_from_slice(&self_pid.to_le_bytes());
        reply._reserved[4..8].copy_from_slice(&(SERVER_ENDPOINT_ID as u32).to_le_bytes());
        reply._reserved[8] = ops.backend_kind() as u8;
        reply._reserved[9] = self.is_security_alert_active(ops.monotonic_ms()) as u8;
        reply._reserved[12..16].copy_from_slice(&total_plays.to_le_bytes());
        reply
    }

    fn handle_stats<O: AudioOps>(
        &mut self,
        ops: &O,
        sender_pid: u32,
        sender_class: u8,
    ) -> syscall::AudioReply {
        if !is_supervisor(sender_pid, sender_class) {
            self.record_denied();
            return reply_error(syscall::EPERM);
        }
        let snap = self.stats_snapshot(ops);
        let mut reply = reply_ok();
        reply._reserved[0] = snap.backend as u8;
        reply._reserved[1] = snap.security_alert_active as u8;
        reply._reserved[2..4]
            .copy_from_slice(&(snap.hw_errors.min(u16::MAX as u32) as u16).to_le_bytes());
        reply._reserved[4..8].copy_from_slice(&snap.sounds_played.to_le_bytes());
        reply._reserved[8..12].copy_from_slice(&snap.beeps_played.to_le_bytes());
        reply._reserved[12..16].copy_from_slice(&snap.denied_requests.to_le_bytes());
        reply
    }
}

/// Dispatches an authenticated `AudioRequest` with global Zero-Trust confinement and
/// reply-endpoint anti-spoofing enforcement.
pub fn dispatch_request_with<O: AudioOps>(
    service: &mut AudioService,
    ops: &mut O,
    req: &syscall::AudioRequest,
    received_bytes: usize,
    self_pid: u32,
) -> DispatchOutcome {
    if req.sender_pid == 0 {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EACCES),
            reply_target: 0,
        };
    }

    if received_bytes < AUDIO_REQ_MIN_HEADER_SIZE {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EINVAL),
            reply_target: 0,
        };
    }

    if !validate_reply_endpoint(req.sender_pid, req.reply_endpoint) {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM),
            reply_target: 0,
        };
    }
    let reply_target = req.reply_endpoint;

    let restrictions = ops.peer_restrictions(req.sender_pid);
    if (restrictions & syscall::EXO_RESTRICT_SANDBOX_FULL) != 0 {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM),
            reply_target,
        };
    }

    if req.msg_type == AUDIO_MSG_HEARTBEAT {
        return DispatchOutcome {
            reply: service.handle_heartbeat(ops, self_pid),
            reply_target,
        };
    }

    if (restrictions & syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC) != 0 {
        service.record_denied();
        return DispatchOutcome {
            reply: reply_error(syscall::EPERM),
            reply_target,
        };
    }

    let sender_class = ops.peer_class(req.sender_pid);
    let reply = match req.msg_type {
        syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND => {
            if received_bytes < AUDIO_REQ_ONE_ARG_SIZE {
                service.record_denied();
                reply_error(syscall::EINVAL)
            } else {
                service.handle_play_sound(ops, req.sender_pid, sender_class, req.a)
            }
        }
        syscall::AUDIO_MSG_BEEP => {
            if received_bytes < AUDIO_REQ_TWO_ARG_SIZE {
                service.record_denied();
                reply_error(syscall::EINVAL)
            } else {
                service.handle_beep(ops, req.sender_pid, sender_class, req.a, req.b)
            }
        }
        syscall::AUDIO_MSG_STOP => service.handle_stop(ops, req.sender_pid, sender_class),
        AUDIO_MSG_STATS => service.handle_stats(ops, req.sender_pid, sender_class),
        _ => {
            service.record_denied();
            reply_error(syscall::EINVAL)
        }
    };

    DispatchOutcome {
        reply,
        reply_target,
    }
}
