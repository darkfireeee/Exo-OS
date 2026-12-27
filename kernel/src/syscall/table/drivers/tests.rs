//! Unit tests: who may claim what.

use crate::memory::dma::core::types::DmaMapFlags;
use crate::syscall::numbers::*;
use pci_types::PciAddress;

use super::arguments::sanitize_user_dma_map_flags;
use super::policy::{
    NetDmaPolicy, is_framebuffer_info_authorized, is_pci_claim_authorized,
    is_pci_topology_authorized, network_dma_policy,
};
use crate::security::zero_trust::restriction_flags;
use crate::security::ServiceClass;

#[test]
fn network_dma_policy_is_fail_closed() {
    use NetDmaPolicy::*;
    // Non-network callers are out of scope whatever the IOMMU state.
    for (iso, vtd, strict) in [
        (false, false, false),
        (false, true, true),
        (true, true, false),
    ] {
        assert_eq!(network_dma_policy(false, iso, vtd, strict), NotNetwork);
    }
    // Hardware-translated NIC domain: allowed in every build.
    assert_eq!(network_dma_policy(true, true, true, false), Isolated);
    assert_eq!(network_dma_policy(true, true, true, true), Isolated);
    // VT-d present but domain not hardware-translated: denied, strict or not.
    assert_eq!(network_dma_policy(true, false, true, false), Denied);
    assert_eq!(network_dma_policy(true, false, true, true), Denied);
    // No VT-d at all: denied only in strict builds.
    assert_eq!(network_dma_policy(true, false, false, true), Denied);
    assert_eq!(
        network_dma_policy(true, false, false, false),
        PassthroughTolerated
    );
}

#[test]
fn dma_alloc_user_flags_never_carry_bypass_iommu() {
    // Bit 4 alone is stripped.
    assert_eq!(sanitize_user_dma_map_flags(1 << 4).0, 0);
    // Every bit set: only BYPASS_IOMMU disappears.
    let all = sanitize_user_dma_map_flags(u32::MAX as u64);
    assert!(!all.contains(DmaMapFlags::BYPASS_IOMMU));
    assert_eq!(all.0, u32::MAX & !DmaMapFlags::BYPASS_IOMMU.0);
    // Legitimate flags are preserved untouched.
    let legit = DmaMapFlags::DMA32.0 | DmaMapFlags::CONTIGUOUS.0 | DmaMapFlags::CACHE_SYNC.0;
    assert_eq!(
        sanitize_user_dma_map_flags((legit | DmaMapFlags::BYPASS_IOMMU.0) as u64).0,
        legit
    );
    // Today's callers (virtio_net virtqueue.rs, network_server buf_pool.rs) pass 0.
    assert_eq!(sanitize_user_dma_map_flags(0).0, 0);
}

#[test]
fn pci_claim_alignment_allows_control_plane_and_driver_self_claims() {
    // Control plane (`device_server` / `init_server`) delegating to real hardware drivers.
    for driver_class in [
        ServiceClass::VirtioDriver,
        ServiceClass::NetworkServer,
        ServiceClass::FbServer,
        ServiceClass::AudioServer,
        ServiceClass::UsbServer,
        ServiceClass::Ps2Driver,
    ] {
        assert_eq!(
            is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 20, driver_class, 0),
            Ok(())
        );
        assert_eq!(
            is_pci_claim_authorized(1, ServiceClass::InitServer, 0, 20, driver_class, 0),
            Ok(())
        );
        // Driver self-claim (`owner_pid == caller_pid`).
        assert_eq!(
            is_pci_claim_authorized(20, driver_class, 0, 20, driver_class, 0),
            Ok(())
        );
    }
}

#[test]
fn pci_claim_alignment_blocks_unprivileged_delegation_and_confinement() {
    // Non-driver classes cannot self-claim or receive delegated claims.
    for denied_class in [
        ServiceClass::Unknown,
        ServiceClass::Exosh,
        ServiceClass::ExoCompositor,
        ServiceClass::SchedulerServer,
        ServiceClass::VfsServer,
        ServiceClass::MemoryServer,
        ServiceClass::CryptoServer,
    ] {
        assert_eq!(
            is_pci_claim_authorized(40, denied_class, 0, 40, denied_class, 0),
            Err(EACCES)
        );
        assert_eq!(
            is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 40, denied_class, 0),
            Err(EACCES)
        );
    }

    // Drivers cannot claim on behalf of another PID.
    assert_eq!(
        is_pci_claim_authorized(
            20,
            ServiceClass::VirtioDriver,
            0,
            21,
            ServiceClass::VirtioDriver,
            0
        ),
        Err(EACCES)
    );

    // Infrastructure PIDs 1 and 2 cannot be delegated PCI ownership.
    assert_eq!(
        is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 1, ServiceClass::VirtioDriver, 0),
        Err(EACCES)
    );
    assert_eq!(
        is_pci_claim_authorized(6, ServiceClass::DeviceServer, 0, 2, ServiceClass::VirtioDriver, 0),
        Err(EACCES)
    );

    // Confined caller or target is rejected with EPERM.
    assert_eq!(
        is_pci_claim_authorized(
            20,
            ServiceClass::VirtioDriver,
            restriction_flags::SANDBOX_FULL,
            20,
            ServiceClass::VirtioDriver,
            0
        ),
        Err(EPERM)
    );
    assert_eq!(
        is_pci_claim_authorized(
            6,
            ServiceClass::DeviceServer,
            0,
            20,
            ServiceClass::VirtioDriver,
            restriction_flags::NO_RING1_CRITICAL_IPC
        ),
        Err(EPERM)
    );
}

#[test]
fn pci_topology_alignment_allows_audio_usb_and_rejects_self_loop() {
    let dev = PciAddress::new(0, 0, 3, 0);
    let root = PciAddress::new(0, 0, 0, 0);

    for allowed in [
        ServiceClass::InitServer,
        ServiceClass::DeviceServer,
        ServiceClass::ExoShield,
        ServiceClass::VirtioDriver,
        ServiceClass::AudioServer,
        ServiceClass::UsbServer,
        ServiceClass::NetworkServer,
        ServiceClass::FbServer,
    ] {
        assert_eq!(is_pci_topology_authorized(10, allowed, 0, dev, root), Ok(()));
    }

    // Self-loop bridge rejected.
    assert_eq!(
        is_pci_topology_authorized(6, ServiceClass::DeviceServer, 0, dev, dev),
        Err(EINVAL)
    );
    // Unprivileged or confined callers rejected.
    assert_eq!(
        is_pci_topology_authorized(40, ServiceClass::Exosh, 0, dev, root),
        Err(EACCES)
    );
    assert_eq!(
        is_pci_topology_authorized(
            10,
            ServiceClass::AudioServer,
            restriction_flags::SANDBOX_FULL,
            dev,
            root
        ),
        Err(EPERM)
    );
}

#[test]
fn framebuffer_info_goes_to_the_announced_server_only() {
    use crate::security::zero_trust::restriction_flags;
    use crate::security::ServiceClass;
    assert_eq!(is_framebuffer_info_authorized(13, ServiceClass::FbServer, 0), Ok(()));
    assert_eq!(is_framebuffer_info_authorized(1, ServiceClass::InitServer, 0), Ok(()));
    // Whatever the name, the parent or the user of the program is.
    for class in [ServiceClass::Unknown, ServiceClass::AudioServer, ServiceClass::ExoCompositor] {
        assert_eq!(is_framebuffer_info_authorized(16, class, 0), Err(EACCES));
    }
    for flag in [restriction_flags::SANDBOX_FULL, restriction_flags::NO_RING1_CRITICAL_IPC] {
        assert_eq!(is_framebuffer_info_authorized(13, ServiceClass::FbServer, flag), Err(EPERM));
    }
}
