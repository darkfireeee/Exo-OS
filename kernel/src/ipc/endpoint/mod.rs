// kernel/src/ipc/endpoint/mod.rs
//
// IPC endpoint module.

pub mod registry;

pub use registry::{
    lookup_endpoint, register_endpoint, unregister_endpoint, unregister_endpoint_by_id,
};
