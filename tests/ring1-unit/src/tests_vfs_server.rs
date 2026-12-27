//! Unit tests of `vfs_server`.

use exo_vfs_server::mount_table::{fnv32, parse_and_mount, FsType, MountTable};

#[test]
fn test_fnv32_distinct_pseudo_fs() {
    assert_eq!(fnv32(b""), 2166136261u32);
    assert_ne!(fnv32(b"/proc"), fnv32(b"/sys"));
    assert_ne!(fnv32(b"/proc"), fnv32(b"/dev"));
    assert_ne!(fnv32(b"/sys"), fnv32(b"/dev"));
}

#[test]
fn test_mount_table_defaults_replace_remove_and_capacity() {
    let mut t = MountTable::new();
    t.mount_defaults();
    assert_eq!(t.active_count(), 3);
    assert_eq!(t.find_by_path(b"/proc").unwrap().fs_type, FsType::ProcFs);
    assert_eq!(t.find_by_path(b"/sys").unwrap().fs_type, FsType::SysFs);
    assert_eq!(t.find_by_path(b"/dev").unwrap().fs_type, FsType::DevFs);

    assert!(t.remove(b"/proc").is_some());
    assert_eq!(t.active_count(), 2);
    assert!(t.find_by_path(b"/proc").is_none());

    let mut full = MountTable::new();
    for i in 0u64..32 {
        let p = format!("/mnt/v{i}");
        full.add_or_replace(FsType::ExoFs, p.as_bytes(), i).unwrap();
    }
    assert_eq!(
        full.add_or_replace(FsType::ExoFs, b"/mnt/overflow", 0xFFFF),
        Err(exo_syscall_abi::ENOSPC)
    );
}

#[test]
fn test_parse_and_mount_wire_payload() {
    let mut t = MountTable::new();
    assert_eq!(parse_and_mount(&mut t, &[0u8; 5]), Err(exo_syscall_abi::EINVAL));

    let mut payload = [0u8; 32];
    payload[0] = 1; // ExoFs
    let blob: u64 = 0x1122_3344_5566_7788;
    payload[5..13].copy_from_slice(&blob.to_le_bytes());
    payload[13] = b'/';
    let (_, out_blob) = parse_and_mount(&mut t, &payload).expect("valid mount");
    assert_eq!(out_blob, blob);
    assert_eq!(t.find_by_path(b"/").unwrap().root_blob, blob);
}
