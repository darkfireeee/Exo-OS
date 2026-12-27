//! Unit tests of `audio_server`.

use exo_audio_drivers::{synth, AudioDevice, AudioError, HdaDriver, VirtioSoundDriver};
use exo_audio_server::protocol::{
    decode_audio_request, validate_reply_endpoint, AUDIO_MSG_HEARTBEAT, AUDIO_MSG_STATS,
    AUDIO_REQ_MIN_HEADER_SIZE, AUDIO_REQ_SIZE, SERVER_ENDPOINT_ID,
};
use exo_audio_server::{
    dispatch_request_with, AudioBackendKind, AudioOps, AudioService, PCM_BUFFER_LEN,
};
use exo_os_drivers::{DeviceInfo, DriverError, ExoDriver, ProbeResult};
use exo_syscall_abi as syscall;
use std::collections::BTreeMap;

struct MockAudioOps {
    classes: BTreeMap<u32, u8>,
    restrictions: BTreeMap<u32, u32>,
    backend: AudioBackendKind,
    now_ms: u64,
    played: Vec<(usize, u32, u8)>,
    stops: usize,
    fail_play: Option<AudioError>,
}

impl MockAudioOps {
    fn new(backend: AudioBackendKind) -> Self {
        let mut classes = BTreeMap::new();
        classes.insert(1, syscall::SVC_INIT_SERVER);
        classes.insert(10, syscall::SVC_EXO_SHIELD);
        classes.insert(12, syscall::SVC_TTY_SERVER);
        classes.insert(16, syscall::SVC_AUDIO_SERVER);
        classes.insert(30, syscall::SVC_EXO_COMPOSITOR);
        classes.insert(40, syscall::SVC_EXOSH);
        classes.insert(50, syscall::SVC_UNKNOWN);
        classes.insert(51, syscall::SVC_UNKNOWN);
        Self {
            classes,
            restrictions: BTreeMap::new(),
            backend,
            now_ms: 1_000,
            played: Vec::new(),
            stops: 0,
            fail_play: None,
        }
    }
}

impl AudioOps for MockAudioOps {
    fn play_pcm(&mut self, samples: &[i16], rate: u32, channels: u8) -> Result<(), AudioError> {
        if let Some(err) = self.fail_play {
            return Err(err);
        }
        self.played.push((samples.len(), rate, channels));
        Ok(())
    }

    fn stop(&mut self) {
        self.stops += 1;
    }

    fn backend_kind(&self) -> AudioBackendKind {
        self.backend
    }

    fn peer_class(&self, pid: u32) -> u8 {
        *self.classes.get(&pid).unwrap_or(&syscall::SVC_UNKNOWN)
    }

    fn peer_restrictions(&self, pid: u32) -> u32 {
        *self.restrictions.get(&pid).unwrap_or(&0)
    }

    fn monotonic_ms(&self) -> u64 {
        self.now_ms
    }
}

fn make_req(
    sender_pid: u32,
    msg_type: u32,
    reply_endpoint: u64,
    a: u32,
    b: u32,
) -> syscall::AudioRequest {
    syscall::AudioRequest {
        sender_pid,
        msg_type,
        reply_endpoint,
        a,
        b,
        _reserved: [0; 16],
    }
}

#[test]
fn test_audio_server_confinement_reply_anti_spoofing_and_var16() {
    assert_eq!(AUDIO_REQ_SIZE, 40);
    assert_eq!(core::mem::size_of::<syscall::AudioReply>(), 24);

    // validate_reply_endpoint blocks foreign PIDs, low Ring 1 endpoints, and bit-63 spoofs.
    assert!(validate_reply_endpoint(40, 0));
    assert!(validate_reply_endpoint(40, 40));
    assert!(validate_reply_endpoint(40, (40u64 << 32) | 0x5701));
    assert!(!validate_reply_endpoint(40, 1));
    assert!(!validate_reply_endpoint(40, 10));
    assert!(!validate_reply_endpoint(40, (10u64 << 32) | 1));
    assert!(!validate_reply_endpoint(40, (1u64 << 63) | (40u64 << 32) | 1));
    assert!(!validate_reply_endpoint(0, 1));

    let mut svc = Box::new(AudioService::new());
    let mut ops = MockAudioOps::new(AudioBackendKind::Hda);

    // sender_pid == 0 rejected globally with no reply.
    let r0 = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(0, AUDIO_MSG_HEARTBEAT, 1, 0, 0),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(r0.reply.status, syscall::EACCES);
    assert_eq!(r0.reply_target, 0);

    // Truncated frame (< 16 bytes) rejected with EINVAL and no reply.
    let r_short = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(40, syscall::AUDIO_MSG_STOP, 40, 0, 0),
        AUDIO_REQ_MIN_HEADER_SIZE - 1,
        16,
    );
    assert_eq!(r_short.reply.status, syscall::EINVAL);
    assert_eq!(r_short.reply_target, 0);

    // Forged cross-PID reply_endpoint dropped with EPERM and reply_target == 0 (no reflection!).
    let r_spoof = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(40, syscall::AUDIO_MSG_BEEP, 1, 800, 100),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(r_spoof.reply.status, syscall::EPERM);
    assert_eq!(r_spoof.reply_target, 0);
    assert!(ops.played.is_empty());

    // SANDBOX_FULL blocked on ALL opcodes including heartbeat.
    ops.restrictions.insert(40, syscall::EXO_RESTRICT_SANDBOX_FULL);
    let r_sb = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(40, AUDIO_MSG_HEARTBEAT, 40, 0, 0),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(r_sb.reply.status, syscall::EPERM);
    assert_eq!(r_sb.reply_target, 40);

    // NO_RING1_CRITICAL_IPC allows heartbeat but denies playback.
    ops.restrictions
        .insert(40, syscall::EXO_RESTRICT_NO_RING1_CRITICAL_IPC);
    let r_hb = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(40, AUDIO_MSG_HEARTBEAT, 40, 0, 0),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(r_hb.reply.status, 0);
    assert_eq!(
        u32::from_le_bytes(r_hb.reply._reserved[0..4].try_into().unwrap()),
        16
    );
    assert_eq!(
        u32::from_le_bytes(r_hb.reply._reserved[4..8].try_into().unwrap()),
        SERVER_ENDPOINT_ID as u32
    );
    assert_eq!(r_hb.reply._reserved[8], AudioBackendKind::Hda as u8);
    let r_crit = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(r_crit.reply.status, syscall::EPERM);

    // decode_audio_request accepts 16..=240B frames (200B cap-token envelopes & 128B VAR-16
    // probes without triggering Ring 0 InnerRing::dequeue EMSGSIZE livelock) and rejects <16B.
    assert_eq!(decode_audio_request(&[0u8; 15]).unwrap_err(), syscall::EINVAL);
    let mut raw_env = [0u8; syscall::IPC_ENVELOPE_SIZE];
    raw_env[0..4].copy_from_slice(&50u32.to_le_bytes());
    raw_env[4..8].copy_from_slice(&syscall::AUDIO_MSG_BEEP.to_le_bytes());
    let var16_ep = (50u64 << 32) | 0x5701;
    raw_env[8..16].copy_from_slice(&var16_ep.to_le_bytes());
    raw_env[16..20].copy_from_slice(&800u32.to_le_bytes());
    raw_env[20..24].copy_from_slice(&100u32.to_le_bytes());
    let (decoded_env, decoded_len) = decode_audio_request(&raw_env).expect("200B envelope decodes");
    assert_eq!(decoded_len, AUDIO_REQ_SIZE);
    assert_eq!(decoded_env.sender_pid, 50);
    assert_eq!(decoded_env.a, 800);
    assert_eq!(decoded_env.b, 100);

    // VAR-16 probe: unprivileged Ring 3 (PID 50, SVC_UNKNOWN) sending 128B AUDIO_MSG_BEEP -> EPERM.
    let (var16_req, var16_len) =
        decode_audio_request(&raw_env[..128]).expect("128B VAR-16 probe decodes cleanly");
    let r_var16 = dispatch_request_with(&mut svc, &mut ops, &var16_req, var16_len, 16);
    assert_eq!(r_var16.reply.status, syscall::EPERM);
    assert_eq!(r_var16.reply_target, var16_ep);
    assert!(ops.played.is_empty());
}

#[test]
fn test_audio_server_acl_security_alert_protection_and_error_propagation() {
    let mut svc = Box::new(AudioService::new());
    let mut ops = MockAudioOps::new(AudioBackendKind::Hda);

    // exosh (PID 40) can play boot chime (`exo chime`) and beep (`exo beep`), but CANNOT spoof SECURITY_ALERT!
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 0, syscall::AUDIO_SOUND_BOOT_COMPLETE, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 40, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EPERM
    );
    // tty_server (PID 12) can beep, CANNOT spoof SECURITY_ALERT or play boot chime.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(12, syscall::AUDIO_MSG_BEEP, 0, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        0
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(12, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 12, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EPERM
    );

    // Unknown sound_id and 0 Hz / 0 ms beep return EINVAL (zero false-positive Ok!).
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(1, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 1, 99, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 0, 100),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EINVAL
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EINVAL
    );

    // Hardware playback errors are propagated (EIO / EBUSY), NEVER swallowed as Ok!
    ops.fail_play = Some(AudioError::HwError);
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(12, syscall::AUDIO_MSG_BEEP, 12, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EIO
    );
    ops.fail_play = None;

    // ExoShield (PID 10) triggers SECURITY_ALERT at t=1000 ms (740 ms duration -> active until 1740 ms).
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(10, syscall::AUDIO_MSG_PLAY_SYSTEM_SOUND, 0, syscall::AUDIO_SOUND_SECURITY_ALERT, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        0
    );
    assert!(svc.is_security_alert_active(ops.now_ms));

    // While SECURITY_ALERT is active, exosh CANNOT stop it (EPERM) or drown it out with beep (EBUSY).
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_STOP, 40, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EBUSY
    );

    // After playback window expires (t=1800 ms), normal beep resumes automatically (no permanent lockout!).
    ops.now_ms = 1_800;
    assert!(!svc.is_security_alert_active(ops.now_ms));
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, syscall::AUDIO_MSG_BEEP, 40, 800, 100),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        0
    );

    // Supervisor STATS (ExoShield allowed, exosh denied).
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            &make_req(40, AUDIO_MSG_STATS, 40, 0, 0),
            AUDIO_REQ_SIZE,
            16,
        )
        .reply
        .status,
        syscall::EPERM
    );
    let st = dispatch_request_with(
        &mut svc,
        &mut ops,
        &make_req(10, AUDIO_MSG_STATS, 10, 0, 0),
        AUDIO_REQ_SIZE,
        16,
    );
    assert_eq!(st.reply.status, 0);
    assert_eq!(st.reply._reserved[0], AudioBackendKind::Hda as u8);
    assert_eq!(
        u16::from_le_bytes(st.reply._reserved[2..4].try_into().unwrap()),
        1 // 1 hw_error
    );
    assert_eq!(
        u32::from_le_bytes(st.reply._reserved[4..8].try_into().unwrap()),
        2 // boot_chime + security_alert
    );
    assert_eq!(
        u32::from_le_bytes(st.reply._reserved[8..12].try_into().unwrap()),
        2 // 2 successful beeps
    );
}

#[test]
fn test_audio_drivers_synth_bounds_hda_validation_and_virtio_honesty() {
    // Synth produces bounded stereo samples fitting completely inside PCM_BUFFER_LEN (65536).
    let mut buf = vec![0i16; PCM_BUFFER_LEN];
    let chime_n = synth::synthesize_boot_chime(&mut buf);
    assert!(chime_n > 0 && chime_n <= PCM_BUFFER_LEN && chime_n % 2 == 0);
    let alert_n = synth::synthesize_security_alert(&mut buf);
    assert!(alert_n > 0 && alert_n <= PCM_BUFFER_LEN && alert_n % 2 == 0);
    // Anti-click fade-in starts at 0 on security alert too.
    assert_eq!(buf[0], 0);
    assert_eq!(buf[1], 0);
    assert_eq!(synth::synthesize_beep(0, 100, &mut buf), 0);
    assert_eq!(synth::synthesize_beep(800, 0, &mut buf), 0);

    // Unattached HdaDriver fails honestly with HwError (never silent Ok).
    let hda = HdaDriver::new();
    assert_eq!(
        hda.play_pcm(&[0i16; 16], synth::SAMPLE_RATE, synth::CHANNELS),
        Err(AudioError::HwError)
    );

    // VirtioSoundDriver refuses false-positive Ok until real virtqueue transport exists.
    let mut virtio = VirtioSoundDriver::new();
    let fake_info = DeviceInfo {
        vendor_id: exo_audio_drivers::virtio_sound::VIRTIO_VENDOR_ID,
        device_id: exo_audio_drivers::virtio_sound::VIRTIO_SOUND_DEVICE_ID,
        class: 0x04,
        subclass: 0x01,
        bdf_raw: 0,
        bar0_phys: 0,
        bar0_size: 0,
        irq_line: 0,
    };
    assert_eq!(virtio.probe(&fake_info), ProbeResult::Maybe);
    assert_eq!(
        virtio.play_pcm(&[0i16; 16], synth::SAMPLE_RATE, synth::CHANNELS),
        Err(AudioError::HwError)
    );
    let fake_handle = exo_os_drivers::DeviceHandle {
        info: fake_info,
        mmio: exo_os_drivers::MmioRegion::empty(),
        irq: exo_os_drivers::IrqHandle::empty(),
        pid: 16,
    };
    assert_eq!(virtio.attach(fake_handle), Err(DriverError::InvalidConfiguration));
}
