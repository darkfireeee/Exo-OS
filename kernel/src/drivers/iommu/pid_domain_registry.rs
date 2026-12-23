//! # drivers/iommu/domain_registry.rs
//!
//! Bidirectional PID <-> IOMMU domain registry.
//! Fixed implementation, allocation-free registry side, compliant with CORR-16/CORR-23.

use spin::Mutex;

use crate::memory::dma::core::types::IommuDomainId;
use crate::memory::dma::iommu::{DomainType, IOMMU_DOMAINS};

const MAX_IOMMU_DOMAINS: usize = 256;
const MAX_DRIVER_DOMAINS: usize = MAX_IOMMU_DOMAINS - 1;
/// Disjoint from `exoseal::NIC_DMA_WHITELIST_BASE` (`0x0001_0000_0000..0x0001_1000_0000`).
const DOMAIN_IOVA_BASE: u64 = 0x0002_0000_0000;
const DOMAIN_IOVA_SLICE_SIZE: u64 = 0x0000_0100_0000;

#[derive(Clone, Copy, Debug)]
struct DomainSlot {
    pid: u32,
    domain: IommuDomainId,
    /// `true` when this PID shares a persistent hardware-owned domain (e.g. `NIC_DOMAIN_ID`)
    /// that must NOT be destroyed when the PID exits (its mappings are revoked separately).
    shared_persistent: bool,
}

struct DomainRegistryInner {
    pid_to_domain: [Option<DomainSlot>; MAX_DRIVER_DOMAINS],
    domain_to_pid: [Option<u32>; MAX_IOMMU_DOMAINS],
}

impl DomainRegistryInner {
    const fn new() -> Self {
        Self {
            pid_to_domain: [None; MAX_DRIVER_DOMAINS],
            domain_to_pid: [None; MAX_IOMMU_DOMAINS],
        }
    }
}

pub struct IommuDomainRegistry {
    inner: Mutex<DomainRegistryInner>,
}

impl IommuDomainRegistry {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(DomainRegistryInner::new()),
        }
    }

    /// Binds `pid` to an existing persistent hardware domain (such as the strict translated
    /// NIC domain). When `is_primary` is `true` (the PCI-claiming NIC driver), `pid` becomes
    /// the primary fault target in `domain_to_pid`; when `false` (`network_server` NetGrant peer),
    /// it only claims `domain_to_pid` if no primary driver has claimed the NIC yet.
    pub fn bind_pid_to_shared_domain(
        &self,
        pid: u32,
        domain: IommuDomainId,
        is_primary: bool,
    ) -> Result<IommuDomainId, ()> {
        if pid == 0 || domain.0 == 0 || domain.0 as usize >= MAX_IOMMU_DOMAINS {
            return Err(());
        }

        let mut inner = self.inner.lock();
        if let Some(pos) = inner
            .pid_to_domain
            .iter()
            .position(|slot| slot.map(|entry| entry.pid == pid).unwrap_or(false))
        {
            if let Some(existing) = inner.pid_to_domain[pos].as_mut() {
                let old_domain = existing.domain;
                let was_shared = existing.shared_persistent;
                if old_domain != domain {
                    existing.domain = domain;
                    existing.shared_persistent = true;
                    if !was_shared && (old_domain.0 as usize) < MAX_IOMMU_DOMAINS {
                        if inner.domain_to_pid[old_domain.0 as usize] == Some(pid) {
                            inner.domain_to_pid[old_domain.0 as usize] = None;
                        }
                        let _ = IOMMU_DOMAINS.with_domain_mut(old_domain, |dom| dom.deactivate());
                        let _ = IOMMU_DOMAINS.destroy_domain(old_domain);
                    }
                }
            }
            if is_primary || inner.domain_to_pid[domain.0 as usize].is_none() {
                inner.domain_to_pid[domain.0 as usize] = Some(pid);
            }
            return Ok(domain);
        }

        let Some(slot) = inner.pid_to_domain.iter_mut().find(|slot| slot.is_none()) else {
            return Err(());
        };
        *slot = Some(DomainSlot {
            pid,
            domain,
            shared_persistent: true,
        });
        if is_primary || inner.domain_to_pid[domain.0 as usize].is_none() {
            inner.domain_to_pid[domain.0 as usize] = Some(pid);
        }
        Ok(domain)
    }

    pub fn ensure_domain(&self, pid: u32) -> Result<IommuDomainId, ()> {
        if pid == 0 {
            return Ok(IommuDomainId(0));
        }

        // `network_server` is the authorized Ring 1 allocator of NIC `NetGrant` RX/TX pools:
        // route its DMA allocations into the strict translated NIC domain when active so ONLY
        // granted NetGrant pages and NIC descriptor rings enter the NIC's hardware SLPT.
        if crate::security::service_class_of(crate::process::core::pid::Pid(pid))
            == crate::security::ServiceClass::NetworkServer
        {
            if let Some(nic_domain) = crate::security::exoseal::active_nic_domain_id() {
                return self.bind_pid_to_shared_domain(pid, nic_domain, false);
            }
        }

        let mut inner = self.inner.lock();

        if let Some(slot) = inner
            .pid_to_domain
            .iter()
            .flatten()
            .find(|slot| slot.pid == pid)
        {
            return Ok(slot.domain);
        }

        let Some((slot_idx, slot)) = inner
            .pid_to_domain
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.is_none())
        else {
            return Err(());
        };
        let iova_base = DOMAIN_IOVA_BASE.saturating_add((slot_idx as u64) * DOMAIN_IOVA_SLICE_SIZE);
        let iova_limit = iova_base.saturating_add(DOMAIN_IOVA_SLICE_SIZE);

        let domain = IOMMU_DOMAINS
            .create_domain(DomainType::Translated, iova_base, iova_limit)
            .map_err(|_| ())?;
        let _ = IOMMU_DOMAINS.with_domain_mut(domain, |dom| dom.activate());

        if domain.0 == 0 || domain.0 as usize >= MAX_IOMMU_DOMAINS {
            let _ = IOMMU_DOMAINS.with_domain_mut(domain, |dom| dom.deactivate());
            return Err(());
        }

        *slot = Some(DomainSlot {
            pid,
            domain,
            shared_persistent: false,
        });
        inner.domain_to_pid[domain.0 as usize] = Some(pid);
        Ok(domain)
    }

    pub fn domain_of_pid(&self, pid: u32) -> Result<IommuDomainId, ()> {
        if pid == 0 {
            return Ok(IommuDomainId(0));
        }

        let inner = self.inner.lock();
        inner
            .pid_to_domain
            .iter()
            .flatten()
            .find(|slot| slot.pid == pid)
            .map(|slot| slot.domain)
            .ok_or(())
    }

    pub fn pid_of_domain(&self, domain_id: IommuDomainId) -> Option<u32> {
        if domain_id.0 as usize >= MAX_IOMMU_DOMAINS {
            return None;
        }
        self.inner.lock().domain_to_pid[domain_id.0 as usize]
    }

    pub fn release_domain(&self, pid: u32) {
        if pid == 0 {
            return;
        }

        let mut inner = self.inner.lock();
        if let Some(slot) = inner
            .pid_to_domain
            .iter_mut()
            .find(|slot| slot.map(|entry| entry.pid == pid).unwrap_or(false))
            .and_then(Option::take)
        {
            if (slot.domain.0 as usize) < MAX_IOMMU_DOMAINS
                && inner.domain_to_pid[slot.domain.0 as usize] == Some(pid)
            {
                inner.domain_to_pid[slot.domain.0 as usize] = None;
            }
            if !slot.shared_persistent {
                let _ = IOMMU_DOMAINS.with_domain_mut(slot.domain, |dom| dom.deactivate());
                let _ = IOMMU_DOMAINS.destroy_domain(slot.domain);
            }
        }
    }
}

pub static IOMMU_DOMAIN_REGISTRY: IommuDomainRegistry = IommuDomainRegistry::new();
