#[cfg(test)]
pub mod smp_tests {
    extern crate std;
    use crate::arch::x86_64::boot::memory_map::{
        MemoryRegion, MemoryRegionType, MEMORY_MAP, MEMORY_REGION_COUNT,
    };
    use crate::drivers::device_claims::{sys_pci_claim, ClaimError, PciBdf, DEVICE_CLAIMS};
    use crate::drivers::iommu::fault_queue::{IommuFaultEvent, IommuFaultQueue};
    use crate::memory::core::types::PhysAddr;
    use core::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn test_01_iommu_queue_hft_smp_stress() {
        println!("\n[TEST 1] HFT SMP Multi-core Stress Test");
        let queue = Arc::new(IommuFaultQueue::new());
        queue.init();

        let producers = 16;
        let consumers = 16;
        let items = 10_000;
        let expected = producers * items;

        let total_popped = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let mut handles = std::vec::Vec::new();

        let start = Instant::now();

        // 16 relentless consumers
        for _ in 0..consumers {
            let q = queue.clone();
            let cp = total_popped.clone();
            handles.push(thread::spawn(move || {
                let target = expected / consumers;
                let mut local = 0;
                while local < target {
                    if q.pop().is_some() {
                        local += 1;
                        cp.fetch_add(1, Ordering::Relaxed);
                    } else {
                        core::hint::spin_loop();
                    }
                }
            }));
        }

        // 16 relentless producers
        for p in 0..producers {
            let q = queue.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..items {
                    let ev = IommuFaultEvent {
                        device_id: p as u16,
                        fault_type: 0,
                        domain_id: 0,
                        faulted_addr: 0,
                    };
                    while !q.push(ev) {
                        core::hint::spin_loop();
                    }
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let dur = start.elapsed();
        println!(
            "-> SUCCES : {} evt traites par 32 coeurs en {:?} (Zero Lock Mutex)",
            total_popped.load(Ordering::Relaxed),
            dur
        );
        assert_eq!(total_popped.load(Ordering::Relaxed), expected as usize);
    }

    #[test]
    fn test_03_iommu_domain_registry_lifecycle() {
        println!("\n[TEST 3] IOMMU domain registry lifecycle");

        crate::drivers::init();

        let pid = 4_242u32;
        crate::drivers::iommu::release_domain_for_pid(pid);

        let first =
            crate::drivers::iommu::ensure_domain_for_pid(pid).expect("premiere allocation domaine");
        assert_ne!(first.0, 0);
        assert_eq!(crate::drivers::iommu::domain_of_pid(pid).ok(), Some(first));
        assert_eq!(crate::drivers::iommu::pid_of_domain(first), Some(pid));

        crate::drivers::iommu::release_domain_for_pid(pid);
        assert!(crate::drivers::iommu::domain_of_pid(pid).is_err());

        let second =
            crate::drivers::iommu::ensure_domain_for_pid(pid).expect("reallocation domaine");
        assert_eq!(second.0, first.0, "le slot domaine doit etre recyclable");

        crate::drivers::iommu::release_domain_for_pid(pid);
    }

    #[test]
    fn test_02_toctou_pci_claim() {
        println!("\n[TEST 2] TOCTOU System PCI Claim Stress Test");
        // TOCTOU attack simulation: 50 threads attempt to register BDF 0x01.00.0 simultaneously
        let phys_base = PhysAddr::new(0xA000_0000);
        let size = 4096;
        let bdf = Some(PciBdf {
            bus: 1,
            dev: 0,
            func: 0,
        });

        let old_count;
        let old_region0;
        unsafe {
            old_count = MEMORY_REGION_COUNT;
            old_region0 = MEMORY_MAP[0];
            MEMORY_MAP[0] = MemoryRegion {
                base: phys_base.as_u64(),
                size: size as u64,
                region_type: MemoryRegionType::Reserved,
            };
            MEMORY_REGION_COUNT = 1;
        }

        let mut handles = std::vec::Vec::new();
        let start = Instant::now();

        for i in 0..50 {
            handles.push(thread::spawn(move || {
                // Only one thread will pass the initial TOCTOU check. The rest will get AlreadyClaimed.
                sys_pci_claim(phys_base, size, i, bdf, 0)
            }));
        }

        let mut successes = 0;
        let mut failures_already_claimed = 0;

        for h in handles {
            match h.join().unwrap() {
                Ok(_) => successes += 1,
                Err(ClaimError::AlreadyClaimed) => failures_already_claimed += 1,
                Err(e) => panic!("Erreur inattendue {:?}", e),
            }
        }

        println!(
            "-> SUCCES TOCTOU : {:?} ecoule. Resultats : {} succes, {} bloqués.",
            start.elapsed(),
            successes,
            failures_already_claimed
        );

        assert_eq!(successes, 1);
        assert_eq!(failures_already_claimed, 49);

        // Cleanup test environment
        DEVICE_CLAIMS.write().clear();
        unsafe {
            MEMORY_MAP[0] = old_region0;
            MEMORY_REGION_COUNT = old_count;
        }
    }

    #[test]
    fn test_04_nic_shared_translated_domain_and_dma_slpt_permissions() {
        use crate::memory::dma::core::mapping::dma_direction_to_slpt_perms;
        use crate::memory::dma::core::types::{DmaDirection, DmaMapFlags};
        use crate::memory::dma::iommu::{
            intel_vtd::is_phys_range_protected_from_device_dma, DomainType, PciBdf, IOMMU_DOMAINS,
        };

        // 1. Verify strict directional SLPT permissions for NetGrant buffers.
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::ToDevice, DmaMapFlags::NONE),
            Some((true, false)),
            "TX NetGrant must be device read-only"
        );
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::FromDevice, DmaMapFlags::NONE),
            Some((false, true)),
            "RX NetGrant must be device write-only"
        );
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::Bidirection, DmaMapFlags::NONE),
            Some((true, true)),
            "Descriptor rings must be R+W"
        );
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::None, DmaMapFlags::NONE),
            None
        );
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::Bidirection, DmaMapFlags::READ_ONLY),
            Some((true, false))
        );
        assert_eq!(
            dma_direction_to_slpt_perms(DmaDirection::Bidirection, DmaMapFlags::WRITE_ONLY),
            Some((false, true))
        );

        // 2. Verify Ring 0 protected memory ranges cannot enter any device SLPT.
        assert!(is_phys_range_protected_from_device_dma(0x0000_0000, 4096)); // null page
        assert!(is_phys_range_protected_from_device_dma(0x0010_0000, 4096)); // Kernel A
        assert!(is_phys_range_protected_from_device_dma(0x0100_0000, 4096)); // ExoPhoenix SSR
        assert!(!is_phys_range_protected_from_device_dma(0x0400_0000, 4096)); // normal DMA RAM

        // 3. Verify shared persistent NIC domain binding between NIC driver (primary)
        //    and network_server (NetGrant peer).
        if IOMMU_DOMAINS.domain_count() == 0 {
            IOMMU_DOMAINS.init();
        }
        let nic_dom = IOMMU_DOMAINS
            .create_domain(DomainType::Translated, 0x0001_0000_0000, 0x0001_1000_0000)
            .expect("create NIC translated domain");
        let nic_bdf = PciBdf::new(0, 4, 0);
        let _ = IOMMU_DOMAINS.with_domain_mut(nic_dom, |d| {
            let _ = d.attach_device(nic_bdf);
            d.activate();
        });
        assert_eq!(IOMMU_DOMAINS.find_domain_for_bdf(nic_bdf), Some(nic_dom));

        let net_srv_pid = 8801u32;
        let nic_drv_pid = 8802u32;
        assert_eq!(
            crate::drivers::iommu::bind_pid_to_nic_domain(net_srv_pid, nic_dom, false),
            Ok(nic_dom)
        );
        assert_eq!(
            crate::drivers::iommu::bind_pid_to_nic_domain(nic_drv_pid, nic_dom, true),
            Ok(nic_dom)
        );
        // Primary hardware driver is the SIGKILL target for hardware DMAR faults on `nic_dom`.
        assert_eq!(crate::drivers::iommu::pid_of_domain(nic_dom), Some(nic_drv_pid));
        assert_eq!(
            crate::drivers::iommu::domain_of_pid(net_srv_pid).ok(),
            Some(nic_dom)
        );
        assert_eq!(
            crate::drivers::iommu::domain_of_pid(nic_drv_pid).ok(),
            Some(nic_dom)
        );

        // Detaching peer or driver MUST NOT destroy the persistent hardware NIC domain.
        crate::drivers::iommu::release_domain_for_pid(net_srv_pid);
        assert!(IOMMU_DOMAINS.with_domain(nic_dom, |d| d.is_active()) == Some(true));
        assert_eq!(crate::drivers::iommu::pid_of_domain(nic_dom), Some(nic_drv_pid));

        crate::drivers::iommu::release_domain_for_pid(nic_drv_pid);
        assert!(IOMMU_DOMAINS.with_domain(nic_dom, |d| d.is_active()) == Some(true));
        assert_eq!(crate::drivers::iommu::pid_of_domain(nic_dom), None);

        // Cleanup synthetic test domain.
        let _ = IOMMU_DOMAINS.destroy_domain(nic_dom);
    }
}
