//! Host unit & integration test suite importing the **real** Ring 1 server `[lib]` crates:
//! - `exo_ipc_router::{registry, exocordon, security_gate, router, load_balancer}`
//! - `exo_init_server::{service, service_table, dependency, supervisor, service_manager}`
//! - `exo_memory_server::{allocator, ipc_bridge, mmap_service, shm_server}`
//! - `exo_crypto_server::{keystore, wire}`
//! - `exo_device_server::{claim_validator, hotplug, iommu_service, power, protocol, registry}`
//! - `exo_fb_server::{protocol, framebuffer, surface_table, vt_console, cursor, desktop}`
//! - `exo_input_server::{protocol, queue, subscribers}`
//! - `exo_tty_server::protocol`
//! - `exo_vfs_server::mount_table`

#[cfg(test)]
mod tests_administrator;
#[cfg(test)]
mod tests_audio_server;
#[cfg(test)]
mod tests_crypto_server;
#[cfg(test)]
mod tests_device_server;
#[cfg(test)]
mod tests_fb_server;
#[cfg(test)]
mod tests_init_server;
#[cfg(test)]
mod tests_input_server;
#[cfg(test)]
mod tests_ipc_router;
#[cfg(test)]
mod tests_memory_server;
#[cfg(test)]
mod tests_network_server_security;
#[cfg(test)]
mod tests_scheduler_server;
#[cfg(test)]
mod tests_security_p0_p1;
#[cfg(test)]
mod tests_tty_server;
#[cfg(test)]
mod tests_vfs_server;

