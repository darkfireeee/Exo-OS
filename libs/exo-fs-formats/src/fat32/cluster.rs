// drivers/fs/src/fat32/cluster.rs — Cluster helpers  (exo-os-driver-fs)

use super::bpb::ParsedBpb;

/// Returns the first sector of a cluster.
#[inline]
pub fn cluster_to_sector(cluster: u32, bpb: &ParsedBpb) -> u64 {
    bpb.cluster_to_sector(cluster)
}

/// Checks that the cluster number is within the valid range.
#[inline]
pub fn cluster_is_valid(cluster: u32, bpb: &ParsedBpb) -> bool {
    cluster >= 2 && cluster < bpb.cluster_count.saturating_add(2)
}
