use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("servers/syscall_abi must live two levels below repo root")
        .to_path_buf()
}

fn parse_sys_u64_consts(path: &Path) -> BTreeMap<String, u64> {
    let src = fs::read_to_string(path).expect("source file must be readable");
    let mut values = BTreeMap::new();
    let mut pending = Vec::new();

    for line in src.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, rest)) = rest.split_once(": u64") else {
            continue;
        };
        if !name.starts_with("SYS_") {
            continue;
        }
        let Some((_, expr)) = rest.split_once('=') else {
            continue;
        };
        let expr = expr
            .split("//")
            .next()
            .unwrap_or(expr)
            .trim()
            .trim_end_matches(';')
            .trim();
        if let Ok(value) = expr.parse::<u64>() {
            values.insert(name.to_string(), value);
        } else {
            pending.push((name.to_string(), expr.to_string()));
        }
    }

    let mut progressed = true;
    while progressed && !pending.is_empty() {
        progressed = false;
        let mut next = Vec::new();
        for (name, expr) in pending {
            if let Some(value) = values.get(&expr).copied() {
                values.insert(name, value);
                progressed = true;
            } else {
                next.push((name, expr));
            }
        }
        pending = next;
    }

    values
}

/// The only file that defines the numbers.
fn canonical() -> BTreeMap<String, u64> {
    let numbers = parse_sys_u64_consts(&repo_root().join("libs/exo-abi/src/numbers.rs"));
    // A moved file would otherwise make every comparison below pass on empty lists.
    assert!(numbers.len() > 300, "only {} syscall numbers found", numbers.len());
    numbers
}

#[test]
fn syscall_contract_stress_numbers_are_defined_once() {
    let root = repo_root();
    for facade in ["kernel/src/syscall/numbers.rs", "servers/syscall_abi/src/lib.rs"] {
        let own = parse_sys_u64_consts(&root.join(facade));
        assert!(own.is_empty(), "{facade} defines its own numbers: {own:?}");
    }
    let size = exo_syscall_abi::SYSCALL_TABLE_SIZE as u64;
    for (name, value) in canonical() {
        assert!(value < size, "{name} = {value} is outside the dispatch table");
    }
}

/// The C library has its own list, in C.
#[test]
fn syscall_contract_stress_musl_agrees() {
    let header = "libs/musl-exo/arch/x86_64/bits/syscall.h.in";
    let src = fs::read_to_string(repo_root().join(header)).expect("musl syscall list");
    let numbers = canonical();
    let mut compared = 0usize;
    for line in src.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("#define") {
            continue;
        }
        let name = words.next().and_then(|name| name.strip_prefix("__NR_"));
        let value = words.next().and_then(|value| value.parse::<u64>().ok());
        let (Some(name), Some(value)) = (name, value) else { continue };
        // `__NR_exo_net_resolve` is `SYS_NET_RESOLVE`.
        let name = format!("SYS_{}", name.trim_start_matches("exo_").to_uppercase());
        if let Some(canonical) = numbers.get(&name) {
            assert_eq!(value, *canonical, "{name} differs in musl");
            compared += 1;
        }
    }
    assert!(compared > 200, "only {compared} numbers compared with musl");
}

#[test]
fn syscall_contract_stress_exofs_range_is_complete_and_contiguous() {
    let abi = canonical();

    let expected = [
        ("SYS_EXOFS_PATH_RESOLVE", 500),
        ("SYS_EXOFS_OBJECT_OPEN", 501),
        ("SYS_EXOFS_OBJECT_READ", 502),
        ("SYS_EXOFS_OBJECT_WRITE", 503),
        ("SYS_EXOFS_OBJECT_CREATE", 504),
        ("SYS_EXOFS_OBJECT_DELETE", 505),
        ("SYS_EXOFS_OBJECT_STAT", 506),
        ("SYS_EXOFS_OBJECT_SET_META", 507),
        ("SYS_EXOFS_GET_CONTENT_HASH", 508),
        ("SYS_EXOFS_SNAPSHOT_CREATE", 509),
        ("SYS_EXOFS_SNAPSHOT_LIST", 510),
        ("SYS_EXOFS_SNAPSHOT_MOUNT", 511),
        ("SYS_EXOFS_RELATION_CREATE", 512),
        ("SYS_EXOFS_RELATION_QUERY", 513),
        ("SYS_EXOFS_GC_TRIGGER", 514),
        ("SYS_EXOFS_QUOTA_QUERY", 515),
        ("SYS_EXOFS_EXPORT_OBJECT", 516),
        ("SYS_EXOFS_IMPORT_OBJECT", 517),
        ("SYS_EXOFS_EPOCH_COMMIT", 518),
        ("SYS_EXOFS_OPEN_BY_PATH", 519),
        ("SYS_EXOFS_READDIR", 520),
    ];

    for (name, value) in expected {
        assert_eq!(abi.get(name).copied(), Some(value), "{name}");
    }

    let mut seen = [false; 21];
    for (name, value) in &abi {
        if !name.starts_with("SYS_EXOFS_")
            || matches!(
                name.as_str(),
                "SYS_EXOFS_FIRST" | "SYS_EXOFS_LAST" | "SYS_EXOFS_COUNT"
            )
        {
            continue;
        }
        assert!(
            (500..=520).contains(value),
            "{name} escaped ExoFS range with {value}"
        );
        let idx = (*value - 500) as usize;
        assert!(!seen[idx], "duplicate ExoFS syscall number {value}");
        seen[idx] = true;
    }

    assert!(seen.into_iter().all(|present| present));
}
