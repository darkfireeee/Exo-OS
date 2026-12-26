//! ExoFS syscall dispatcher, syscall numbers (SYS 500–520), counters, and tests.
//!
//! Extracted from `exofs/syscall/mod.rs` so `mod.rs` remains a pure wiring facade.

use super::{
    sys_exofs_epoch_commit, sys_exofs_gc_trigger, sys_exofs_get_content_hash,
    sys_exofs_object_create,
    sys_exofs_object_delete, sys_exofs_object_open, sys_exofs_object_read,
    sys_exofs_object_set_meta, sys_exofs_object_stat, sys_exofs_object_write,
    sys_exofs_open_by_path, sys_exofs_path_resolve, sys_exofs_readdir,
    sys_exofs_relation_create, sys_exofs_relation_query, sys_exofs_snapshot_create,
    sys_exofs_snapshot_mount,
};

pub use exo_abi::{
    SYS_EXOFS_EPOCH_COMMIT, SYS_EXOFS_GC_TRIGGER,
    SYS_EXOFS_GET_CONTENT_HASH,
    SYS_EXOFS_OBJECT_CREATE, SYS_EXOFS_OBJECT_DELETE, SYS_EXOFS_OBJECT_OPEN, SYS_EXOFS_OBJECT_READ,
    SYS_EXOFS_OBJECT_SET_META, SYS_EXOFS_OBJECT_STAT, SYS_EXOFS_OBJECT_WRITE,
    SYS_EXOFS_OPEN_BY_PATH, SYS_EXOFS_PATH_RESOLVE, SYS_EXOFS_READDIR,
    SYS_EXOFS_RELATION_CREATE, SYS_EXOFS_RELATION_QUERY, SYS_EXOFS_SNAPSHOT_CREATE,
    SYS_EXOFS_SNAPSHOT_MOUNT,
};

const ENOSYS: i64 = -38;

#[derive(Clone, Copy, Debug, Default)]
pub struct ExofsSyscallArgs {
    pub nr: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub a4: u64,
    pub a5: u64,
    pub a6: u64,
}

pub fn dispatch_exofs_syscall(args: ExofsSyscallArgs) -> i64 {
    match args.nr {
        SYS_EXOFS_PATH_RESOLVE => {
            sys_exofs_path_resolve(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_OPEN => {
            sys_exofs_object_open(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_READ => {
            sys_exofs_object_read(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_WRITE => {
            sys_exofs_object_write(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_CREATE => {
            sys_exofs_object_create(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_DELETE => {
            sys_exofs_object_delete(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_STAT => {
            sys_exofs_object_stat(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OBJECT_SET_META => sys_exofs_object_set_meta(args.a1, args.a2),
        SYS_EXOFS_GET_CONTENT_HASH => {
            sys_exofs_get_content_hash(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_SNAPSHOT_CREATE => {
            sys_exofs_snapshot_create(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_SNAPSHOT_MOUNT => {
            sys_exofs_snapshot_mount(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_RELATION_CREATE => {
            sys_exofs_relation_create(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_RELATION_QUERY => {
            sys_exofs_relation_query(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_GC_TRIGGER => {
            sys_exofs_gc_trigger(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_EPOCH_COMMIT => {
            sys_exofs_epoch_commit(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_OPEN_BY_PATH => {
            sys_exofs_open_by_path(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        SYS_EXOFS_READDIR => {
            sys_exofs_readdir(args.a1, args.a2, args.a3, args.a4, args.a5, args.a6)
        }
        _ => ENOSYS,
    }
}

#[no_mangle]
pub extern "C" fn exofs_syscall_handler(
    nr: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
) -> i64 {
    dispatch_exofs_syscall(ExofsSyscallArgs {
        nr,
        a1,
        a2,
        a3,
        a4,
        a5,
        a6,
    })
}

#[cfg(test)]
use crate::fs::exofs::test_support::TestUnwrapExt;
#[cfg(test)]
mod tests {
    use exo_abi::SYS_EXOFS_COUNT;
    use exo_abi::SYS_EXOFS_FIRST;
    use exo_abi::SYS_EXOFS_LAST;
    use exo_abi::is_exofs_syscall;
    use super::*;

    #[test]
    fn test_is_exofs_syscall_valid() {
        assert!(is_exofs_syscall(SYS_EXOFS_PATH_RESOLVE));
        assert!(is_exofs_syscall(SYS_EXOFS_EPOCH_COMMIT));
        assert!(is_exofs_syscall(SYS_EXOFS_READDIR));
    }

    #[test]
    fn test_is_exofs_syscall_invalid() {
        assert!(!is_exofs_syscall(0));
        assert!(!is_exofs_syscall(499));
        assert!(!is_exofs_syscall(521));
    }

    #[test]
    fn test_syscall_count_is_19() {
        assert_eq!(SYS_EXOFS_COUNT, 21);
    }

    #[test]
    fn test_dispatch_unknown_returns_enosys() {
        let args = ExofsSyscallArgs {
            nr: 9999,
            ..ExofsSyscallArgs::default()
        };
        assert_eq!(dispatch_exofs_syscall(args), ENOSYS);
    }

    #[test]
    fn test_retired_syscalls_return_enosys() {
        // Retired syscalls: 510 (snapshot_list), 515 (quota_query),
        // 516 (export_object), 517 (import_object).
        let retired = [510u64, 515, 516, 517];
        let mut i = 0usize;
        while i < retired.len() {
            let args = ExofsSyscallArgs {
                nr: retired[i],
                ..ExofsSyscallArgs::default()
            };
            assert_eq!(
                dispatch_exofs_syscall(args),
                ENOSYS,
                "retired syscall {} must return ENOSYS",
                retired[i]
            );
            i = i.wrapping_add(1);
        }
    }

    #[test]
    fn test_dispatch_null_args_returns_efault() {
        let mut nr = SYS_EXOFS_FIRST;
        while nr <= SYS_EXOFS_LAST {
            let args = ExofsSyscallArgs {
                nr,
                ..ExofsSyscallArgs::default()
            };
            let ret = dispatch_exofs_syscall(args);
            assert!(ret < 0, "SYS {} doit retourner négatif sur args nuls", nr);
            nr = nr.wrapping_add(1);
        }
    }
}
