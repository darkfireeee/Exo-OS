#!/usr/bin/env python3
"""
check_docs_facts.py — Verifies that the numbers and lists quoted by the documentation are
those of the code. Several sessions work on this repository at the same time: a merge can
leave the code right and the text wrong without any conflict.

Checks, in README.md, CLAIMS.md, SECURITY.md, docs/*.md and docs-en/ (not docs/archive, nor
the CORRECTIONS-* registers, which quote what used to be wrong):
  1. IPC routes, service identifiers, syscall table size, servers and coreutils counts.
  2. Every server, library and tool of the Cargo workspaces is listed in
     docs-en/architecture/repository-layout.md, and every server in crates-and-servers.md.
  3. Nothing still says that a feature is missing once its crate exists.
"""
import pathlib
import re
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
LAYOUT = "docs-en/architecture/repository-layout.md"
SERVERS = "docs-en/userspace/crates-and-servers.md"


def read(path: str) -> str:
    return (REPO / path).read_text(encoding="utf-8")


def one(pattern: str, path: str) -> int:
    found = re.search(pattern, read(path), re.S)
    if not found:
        sys.exit(f"check_docs_facts: {pattern!r} not found in {path}: update this script")
    return int(found.group(1))


def members(manifest: str) -> list[str]:
    block = re.search(r"\n\s*members\s*=\s*\[(.*?)\n\]", read(manifest), re.S)
    if not block:
        sys.exit(f"check_docs_facts: no workspace members in {manifest}: update this script")
    text = "\n".join(line.split("#")[0] for line in block.group(1).splitlines())
    return re.findall(r'"([^"]+)"', text)


def main() -> int:
    exocordon = read("servers/ipc_router/src/exocordon.rs")
    graph = re.search(r"AUTHORIZED_GRAPH[^=]*=\s*&?\[(.*?)\n\s*\];", exocordon, re.S)
    if not graph:
        sys.exit("check_docs_facts: AUTHORIZED_GRAPH not found: update this script")
    routes = len(re.findall(r"ServiceId::\w+\s*,\s*(?:\w+:\s*)?ServiceId::\w+", graph.group(1)))
    services = max(int(n) for n in re.findall(r"^\s+\w+\s*=\s*(\d+),", re.search(
        r"enum ServiceId \{(.*?)\n\}", exocordon, re.S).group(1), re.M))
    table = one(r"SYSCALL_TABLE_SIZE: usize = (\d+);", "libs/exo-abi/src/numbers.rs")
    servers = sorted(p.parent.name for p in (REPO / "servers").glob("*/Cargo.toml"))
    coreutils = len(list((REPO / "userspace/apps/coreutils/src/bin").glob("*.rs")))

    # (what, value in the code, how the documentation writes it)
    facts = [
        ("IPC routes", routes, r"\b(\d+)[- ](?:routes?|edges?)\b"),
        ("IPC routes", routes, r"\b(\d+) authorized `\(src_class"),
        ("IPC routes", routes, r"\b(\d+) routes autorisées"),
        ("IPC routes", routes, r"`(\d+)` routes"),
        ("service identifiers", services, r"`ServiceId` \(`1\.\.=(\d+)`"),
        ("syscall table size", table, r"SYSCALL_TABLE_SIZE = (\d+)"),
        ("last syscall number", table - 1, r"(?i)dispatch(?: table)? \(?`?0\.\.=(\d+)"),
        ("last syscall number", table - 1, r"Syscall numbers \(`0\.\.=(\d+)`"),
        ("servers", len(servers), r"Actual Servers in `servers/` \((\d+) crates\)"),
        ("coreutils", coreutils, r"\*\*(\d+) actual binaries\*\*"),
    ]
    missing = [
        ("libs/exo-tls-client", r"(?i)no standard X\.509 TLS|X\.509 TLS 1\.3 / mTLS stack in Ring 3\*\*.*Not implemented"),
        ("servers/net_policy_server", r"(?i)no network policy"),
    ]
    errors = []
    documents = [REPO / name for name in ("README.md", "CLAIMS.md", "SECURITY.md")]
    documents += sorted(p for p in (REPO / "docs").glob("*.md") if not p.name.startswith("CORRECTIONS-"))
    documents += sorted((REPO / "docs-en").rglob("*.md"))
    seen = {what: 0 for what, _, _ in facts}
    for path in documents:
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            where = f"{path.relative_to(REPO)}:{number}"
            for what, value, pattern in facts:
                for quoted in re.findall(pattern, line):
                    seen[what] += 1
                    if int(quoted) != value:
                        errors.append(f"{where}: {what}: {quoted}, but the code has {value}")
            for crate, pattern in missing:
                if (REPO / crate).exists() and re.search(pattern, line):
                    errors.append(f"{where}: says it is missing, but {crate} exists")
    errors += [f"{what}: not quoted anywhere any more: update this script" for what, n in seen.items() if not n]

    layout, catalogue = read(LAYOUT), read(SERVERS)
    for member in members("Cargo.toml") + [f"libs/{m}" for m in members("libs/Cargo.toml")]:
        name = member if member.startswith(("servers/", "tools/", "drivers/")) else member.split("/")[-1]
        if member.startswith(("servers/", "tools/", "libs/")) and f"`{name}`" not in layout:
            errors.append(f"{LAYOUT}: `{name}` is not listed")
    errors += [f"{SERVERS}: `{name}` is not listed" for name in servers if f"| `{name}` |" not in catalogue]

    for error in errors:
        print(f"ERROR {error}")
    print(f"{'FAIL' if errors else 'OK'} check_docs_facts: {len(documents)} documents, "
          f"{sum(seen.values())} numbers compared, {routes} routes, {len(servers)} servers, {len(errors)} errors")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
