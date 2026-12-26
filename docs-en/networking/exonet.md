# ExoNet V5: Network Stack, Authority Model, and `NetGrant` ABI

Exo-OS uses a **single network stack** built around `smoltcp` in `servers/network_server/`, hardened incrementally with the **ExoNet V5** architecture. Rather than rewriting the BSD socket ABI or maintaining two competing IP stacks, V5 preserves the existing socket surface (`net_bridge`), control IPC, and `smoltcp` transport while replacing the trust and DMA boundaries that made V4 unsafe (`BYPASS_IOMMU`, Engine-owned DMA pools, and raw IOVAs over IPC).

> **Source-of-truth note:** This document distinguishes between **what is currently implemented in the repository** (verified against `servers/network_server/` and `drivers/network/`) and **what is specified in the V5 design/migration plan** (`docs/archive/recast/EXOOS_NETWORK_MODULE_V5.md` and `docs/archive/recast/EXONET_V5_NETGRANT_ABI_AND_MIGRATION.md`).

---

## 1. Architecture Overview

```text
Applications (Ring 3 / std::net / POSIX sockets)
  socket / connect / send / recv / bind / listen / accept
                         │
Ring 0                   ▼
┌──────────────────────────────────────────────────────────┐
│ net_bridge (kernel/src/syscall/net_bridge.rs)            │
│   Pointer/FD validation, caller identity, NetGrant       │
└──────────────────────────────────────────────────────────┘
                         │ Authenticated control IPC (no raw IOVAs)
Stratum 1 (DPL 3)        ▼
┌───────────────────────────┐   ┌──────────────────────────┐
│ Engine (network_server)   │   │ Arbiter (target V5)      │
│   smoltcp, SocketTable,   │   │   net_policy_server      │
│   DHCP, ICMP, routing     │   │   Pacts, leases, revoke  │
└─────────────┬─────────────┘   └──────────────────────────┘
              │ NetGrantDesc / SPSC ring (and target DmaLease)
              ▼
┌───────────────────────────┐
│ Portal (network drivers)  │
│   virtio_net / e1000 /    │
│   loopback                │
│   NIC, IRQ, IOMMU, DMA    │
└─────────────┬─────────────┘
              ▼
        LAN / Internet
```

### Component Boundaries (V5 Design Contract)

| Component | Owns | Allowed | Forbidden |
| :--- | :--- | :--- | :--- |
| **Application** | Data & POSIX FDs | Request flows allowed by its Pact | Discovering the capability graph, programming the NIC, creating leases |
| **`net_bridge` (Ring 0)** | ABI validation, caller context, `NetGrant` lifetime | Temporary copy/map for a socket call | Choosing destinations or publishing DMA |
| **Engine (`network_server`)** | Sockets, `smoltcp`, flow tables, hot-path budgets | Parsing L3/L4, scheduling admitted flows (`Brin`) | Obtaining IOVAs, calling `SYS_DMA_ALLOC`, modifying policy |
| **Portal (NIC drivers)** | PCI, IRQ, VirtIO/e1000, IOMMU, DMA pages | Allocating/publishing/quarantining DMA pages, L2 filtering | Deciding which users or services may communicate |
| **Arbiter (`net_policy_server`, target)** | Pacts, generations, leases, open decisions | Compiling policy, delegating attenuated rights | Reading payloads, handling IRQs, mapping DMA |
| **Console / Lens (target)** | Administrative UX and filtered observability | Submitting mutations within an `Enveloppe`, reading permitted metadata | Self-granting higher limits, DMA access, reading payloads by default |
| **Couronne (target)** | Offline root & recovery | Authorizing exceptional defined operations | Acting as a daily networking account |

---

## 2. Actual Code Layout & Drivers

### 2.1 Network Drivers (`drivers/network/`)

There are **5 workspace crates** under `drivers/network/`:

| Crate / Directory | Role | Key Modules (`src/`) |
| :--- | :--- | :--- |
| `drivers/network/common` | Shared low-level framing, DMA helpers, and ExoNet V5 `NetGrant` contracts | `arp.rs`, `checksum.rs`, `dma_buf.rs`, `ether.rs`, `ipv4.rs`, `lib.rs`, `netgrant.rs`, `pci_scan.rs`, `ring_channel.rs` |
| `drivers/network/realtek` | Realtek RTL8139C+ and gigabit cards (RTL8168, RTL8111, RTL8169), used by the process below | `card.rs`, `chip.rs`, `ring.rs` |
| `drivers/network/e1000` | Intel gigabit cards, or one of Realtek when there is none | `grant_adapter.rs`, `interrupt.rs`, `mac.rs`, `main.rs`, `pci.rs`, `regs.rs`, `rx.rs`, `tx.rs` |
| `drivers/network/loopback` | Virtual local loopback interface (`127.0.0.1`) | `echo.rs`, `grant_loop.rs`, `main.rs`, `state.rs` |
| `drivers/network/virtio_net` | VirtIO-Net PCI driver | `config.rs`, `grant_bridge.rs`, `interrupt.rs`, `mac.rs`, `main.rs`, `net.rs`, `pci.rs`, `virtqueue.rs` |

### 2.2 Network Server (`servers/network_server/`)

The logical Stratum 1 (hardware DPL 3) `exo-network-server` crate (`#![no_std]` with `baremetal-bin` feature) depends on `spin`, `smoltcp` (`workspace = true`), and `exo-syscall-abi`. Its actual source modules under `servers/network_server/src/` are:

- `main.rs`, `lib.rs` — Server entry point and library exports
- `smoltcp_iface/` — `mod.rs`, `domains.rs`, `iface_ops.rs`, `ipv6.rs`, `lifetime.rs`, `local.rs`, `phy_dev.rs`, `socket_io.rs`, `storage.rs`
- `buf_pool.rs` — Packet buffer pool
- `dhcp.rs` — DHCPv4 client
- `driver_link.rs` — IPC link to network drivers
- `icmp.rs` — ICMP support
- `martian.rs` — Refuses frames that claim to come from inside the machine
- `links.rs`, `smoltcp_iface/link.rs` — The memory of the TCP connections, shared with the kernel (below)
- `loopback_dev.rs` — Packets from this machine to itself, read where they were written
- `mss.rs` — Size of the segments of TCP over IPv6
- `ndp.rs` — IPv6 addresses, routers and name servers of the link
- `protocol.rs` — Control/data wire protocol
- `routing.rs` — IPv4 routing table
- `socket_table.rs` — Active socket table
- `stats.rs` — Counters and diagnostics
- `tcp_store.rs` — Bounded TCP state diagnostics
- `transient_drain.rs` — Transient drain handling
- `virtio_device.rs` — VirtIO device adapter

### 2.3 The bytes of the TCP connections

A `read`, `write` or `poll` of a TCP connection that goes well is no message (`libs/exo-wire/src/link.rs`, `kernel/src/syscall/net_bridge/link.rs`). The buffers of `smoltcp` are in the memory of the server. The kernel copies the bytes of a program straight into the one that sends, and those that have come straight out of the other one. Both sides only exchange counters, in a `Link` of 64 bytes for each connection.

- **Receiving**: the server says how many bytes have come, the kernel how many it has read.
- **Sending**: the server lends a piece of its buffer, and takes it back in one atomic operation. `smoltcp` starts again from the beginning of a buffer that has emptied: the server then takes the piece back, and moves what the kernel had just written.
- **Bells**: the kernel rings the server when it sleeps, by a message of 4 bytes. The server tells the kernel when a program waits for what has changed (`SYS_NET_READY`).
- **Everything else** is still asked by message: the first bytes of a connection, its end, its errors, `shutdown`.

What keeps this safe:

- No program sees this memory. None can change it while the server reads it.
- The kernel checks every counter against the size of the buffer: a server that lies only harms its own connections.
- **Sizes**: 256 KiB each way. The first eight connections that a program opens to another machine have 4 MiB to receive and 2 MiB to send (`places.rs`), given back once they are over: what can be on its way at a time decides how fast a far computer can send. The others stay small, so that computers that send to programs that do not read cannot fill the memory. The link says where the buffers of its connection are.

### Between the server and the driver of the card

One message, `PacketsMsg` (`libs/exo-wire/src/net.rs`), goes both ways: up to 30 packets, and 28 buffers that are free again. A driver sends it when packets have come (`NET_CTRL_RX_READY`), and the server when some have to leave (`NET_CTRL_TX_SUBMIT`). Each message wakes whoever gets it, so that:

- free buffers wait for the next packets, or to be sixteen; the server gives the last ones back when nothing else happens;
- the server takes all the messages that wait before it works, up to 64 packets;
- a driver tells its card once for all the packets of a message. Those that have no place in the ring of the card wait in the driver (`Waiting`);
- the server only listens to the process that it gave the buffers to, and only takes back those that it has lent.

### Losses

`smoltcp` is in the repository (`libs/vendors/smoltcp`, changes in its `EXO-OS.md`): it repairs all the losses of a round trip together, with selective acknowledgements (RFC 6675), and uses CUBIC. `servers/network_server/tests/far_and_lossy.rs` runs it on a simulated link, and `lying_peer.rs` against a computer that lies about what it has received.
- The memory of a connection goes to another one only once the kernel has stopped copying from it (`busy`). Otherwise a program could read the bytes of somebody else.
- The kernel refuses what a process may not send any more, whoever opened the connection.

### 2.4 IPv6

One type holds every address, `exo_wire::Ip`: 16 bytes, with IPv4 as `::ffff:a.b.c.d`. The kernel, the
Engine, the Arbiter and the policy compare addresses only in this form, so a rule cannot be avoided by
writing an address in the other way.

- **Addresses** (`ndp.rs`): found from the announcements of the routers (RFC 4861, 4862), without DHCPv6.
  The last 64 bits depend on the network and on a secret of the machine (RFC 7217): the same after a
  restart, unrelated from one network to the next, and never the number of the card. An address is used once
  nobody else on the link has claimed it; otherwise another one is made. Name servers come from RFC 8106.
- **IPv4 beside it**: without a DHCP server the IPv4 address is only a guess, dropped as soon as IPv6 works.
- **Sockets**: `AF_INET6` hears both kinds unless `IPV6_V6ONLY`, as on Linux. A connected UDP socket only
  hears its peer.
- **Which address speaks**: RFC 6724, so never one of a network that is being given up if there is another.
- **Sizes**: TCP pieces are at most 1220 bytes, which every link carries. Fragments are not supported in
  IPv6: a datagram of more than 1452 bytes is refused with `EMSGSIZE`.
- **Not trusted**: neighbour messages that crossed a router (hop limit below 255), announcements that do not
  come from a link-local address, and any frame from or to `::1`, `127.0.0.0/8` or `::ffff:0:0/96`.
  As on every system without a filtering switch, a machine of the same link can still pose as the router.

Checked against the kernel of Linux by `scripts/qemu/run_ipv6_check.py`.

### 2.5 Verification of `BYPASS_IOMMU` Removal

In the current checkout, a search across `servers/network_server/src/` and `drivers/network/` returns **zero occurrences** of `BYPASS_IOMMU`, confirming its removal from the network stack and driver code paths.

---

## 3. Implemented `NetGrant` ABI (`drivers/network/common/src/netgrant.rs`)

The shared `exo_network_common::netgrant` module implements the bounded zero-copy transfer contracts used by `e1000` (`grant_adapter.rs`), `virtio_net` (`grant_bridge.rs`), and `loopback` (`grant_loop.rs`), paired with lock-free bounded SPSC circular rings in `drivers/network/common/src/ring_channel.rs`:

- **Constants:**
  - `NETGRANT_VERSION: u16 = 1`
  - `NETGRANT_SLOT_SIZE: usize = 2048`
  - `NETGRANT_MAX_SLOTS: usize = 256`
- **Flags (`NETGRANT_F_*`):**
  - `NETGRANT_F_READ` (`1 << 0`)
  - `NETGRANT_F_WRITE` (`1 << 1`)
  - `NETGRANT_F_DMA_LOCKED` (`1 << 2`)
  - `NETGRANT_F_TX` (`1 << 3`)
  - `NETGRANT_F_RX` (`1 << 4`)
  - `NETGRANT_F_COMPLETED` (`1 << 5`)
  - `NETGRANT_F_ERROR` (`1 << 6`)
- **Core types (`#[repr(C)]`):**
  - `NetGrantId(pub u32)` — Opaque identifier (`INVALID = u32::MAX`)
  - `NetGrantDesc` — Transfer descriptor containing `slot_id: u32`, `generation_id: u32`, `offset: u16`, `len: u16`, `flags: u32`, `_reserved: u32`. Provides `validate_bounds(max_slot_size)` and `matches_generation(expected_gen)` for anti-TOCTOU/UAF checks.
  - `NetGrantSlot` — Pool slot metadata (`slot_id`, `generation`, `phys_addr`, `virt_addr`, `flags`).
  - `NetGrantRegion` — Pool memory region registered in the IOMMU (`phys_base`, `virt_base`, `total_size`, `slot_size`, `num_slots`) with checked `slot_phys_addr()` / `slot_virt_addr()` helpers.

In `drivers/network/virtio_net/src/grant_bridge.rs`, `VirtioNetGrantBridge` adapts VirtIO-Net header-prefixed RX/TX virtqueue buffers to `NetGrantDesc`/`NetGrantSlot`, incrementing slot `generation` on completion (`complete_rx_packet`, `complete_tx_packet`) and rejecting stale generations or out-of-bounds descriptors in `prepare_tx_packet`.

---

## 4. V5 Design Specification & Migration Plan

The full V5 target specification (`docs/archive/recast/EXOOS_NETWORK_MODULE_V5.md` and `docs/archive/recast/EXONET_V5_NETGRANT_ABI_AND_MIGRATION.md`) defines four bounded kernel extensions (**K1–K4**) and a phased migration (**C0–C5**). These planned kernel extensions are **not all wired in `kernel/src/syscall/numbers.rs` yet** (the proposed `SYS_NET_CONTROL = 550` and `SYS_NET_GRANT = 551` reservations were not taken: 550 is now `SYS_NET_RESOLVE`, network/TLS plan phase 4, see [netpolicy.md](netpolicy.md); the V5 kernel lease model is not implemented).

### 4.1 Closed Kernel Budget (K1–K4)

| Extension | Object | Purpose |
| :--- | :--- | :--- |
| **K1** | Network `CapToken` types | `NetworkPact`, `NetworkLease`, `NetworkSession`, `PortalDevice`, `ObservationScope` |
| **K2** | `NetAuthorityTable` | Compact bounded metadata for Pacts, leases, active flows (`Brin`), revocations, and continuity |
| **K3** | `NetGrant` / `DmaLease` | Synchronous bounded mappings (`AppTxGrant`, `AppRxGrant` up to 64 KiB; single-page `DmaLeaseTx`/`DmaLeaseRx` for MTU v1 ≤ 1500) |
| **K4** | `AuthorityView` | Read-only shared page exposing `{ abi_version, authority_epoch, authority_state, policy_sequence, root_digest_hint, portal_epoch }` |

### 4.2 DMA Page State Machine & RX Return Journal

Each DMA page has exactly one state and one active CPU owner:

`Free` → `MappedEngineTx` → `ReadyTx` → `PublishedTx` → completion (or `Quarantine`)  
`Free` → `PublishedRx` → `MappedEngineRx` → `ReturnPending` → idempotent Portal ack → `PublishedRx` (or `Quarantine`)

Timeouts never return a page directly to `Free`; only an observed NIC completion or a queue/device reset followed by confirmed IOMMU invalidation allows exit from `Quarantine`.

To avoid silent drops in the V4 `[u16; 64]` release buffer, V5 specifies a `ReturnJournal` with a 256-bit `pending` bitmap and versioned **Portal Control V2** messages (`PortalCtrlHeaderV2`, 16 bytes; `ReleaseLeaseBatchV2`, 84 bytes, up to 16 opaque lease slots per batch).

### 4.3 Authority Counters & Fail-Closed Behavior

- `authority_epoch` — Global recovery/rollback counter; invalidates all lease caches.
- `policy_sequence` — Monotonic atomic policy publication counter for audit and snapshots.
- `pact_generation` — Per-Pact generation; invalidates descendant leases and `Brin` flows on revocation.

If the Arbiter is unavailable, the default state is `AuthorityFrozen`: existing listeners may continue accepting up to their cap, and pre-materialized `ContinuityOpen` tickets may be used, while arbitrary new outbound connections return `EAGAIN`/`ENETDOWN`.

> **ExoPhoenix resilience (Option A — closed architectural decision):** UDP resumes statelessly and TCP sessions reconnect from the client (`~354 ms` observed on loopback `127.0.0.1` during `F3`). In-SSR TCP session survival is rejected (`TcpStateStore` = `386 KiB` > `64 KiB` SSR, and `transient_drain.rs` clears `store`).

### 4.4 Pact Profiles

| Profile | Use Case |
| :--- | :--- |
| `PinnedAddress` | Bootstrap, DNS, tests, fixed LAN peer (exact protocol/address/port tuple) |
| `DeviceBound` | Enrolled LAN device (explicit identity + boundary; MAC alone is never a trust root) |
| `NameBoundTls` | Encrypted Internet/LAN service (policy-resolved IP, app validates TLS certificate/name; no SNI sniffing) |
| `NameBoundPlaintextException` | Exceptional legacy internal traffic (bounded private CIDR, expiry, justification, approval, audit) |

### 4.5 V5 Invariants (Summary)

- **V5-1 / V5-2:** Single state and single active CPU owner per DMA page; no reuse after timeout without completion or quiescence.
- **V5-3 / V5-4:** Engine cannot allocate/map/program DMA after C1b; no raw IOVA or cross-process CPU pointers in Portal Control V2.
- **V5-5:** RX returns cleared only after idempotent Portal acknowledgement.
- **V5-6 – V5-10:** No traffic without a valid `Brin`; leases are instance-bound; revocations block new descendant actions; `fork`/`exec`/FD passing never amplify authority; Arbiter failure stays fail-closed.
- **V5-11 / V5-12:** Console/Lens never grant DMA or unapproved payload access; Engine ingress/egress loops are bounded by both packet and cycle budgets.

### 4.6 Migration Gates (C0–C5)

| Phase | Scope | Key Exit Gate |
| :--- | :--- | :--- |
| **C0** | Freeze ABI, baseline tests, `exonet explain`, B0/B2 measurements | Reproducible baseline & vendored `smoltcp` contract test |
| **C1a** | Portal test pool + IOMMU domain fault test (V4 traffic unchanged) | Hardware IOMMU go/no-go |
| **C1b** | Exclusive `portal-v5` boot path, remove Engine DMA/`SYS_DMA_ALLOC`, Control V2 | Engine denied DMA; transport parity |
| **C1c** | Quiescence, reset, `ReturnJournal`, double-ownership tests | **DMA-0**: zero bypass on target path |
| **C2** | K1/K2/K4, `PinnedAddress` Pacts, shadow validation | No unexplained divergence on test Circle |
| **C3** | Enforcement, Console/Lens, listeners/continuity, `fork`/FD rules | No unauthorized open after revocation or freeze |
| **C4** | K3 `NetGrant`, controlled copies, QoS, controlled DNS | DMA states & B2–B4 benchmarks published |
| **C5** | Phoenix recovery, Arbiter/Portal/Engine fault injection, rollout | B5/B5bis & administrative recovery pass |

---

## 5. Observed Live QEMU Boot & Network Verification

The log captured in `docs/archive/avancement/network/network.md` records an interactive boot to `exosh:/$` over QEMU with `virtio_net_driver` (`pid=11`), `e1000_driver` (`pid=10`, hardware absent), `loopback_driver` (`pid=4`), and `network_server` (`pid=12`):

- `ping 10.0.2.2 3` — ICMP echo replies received (`seq=0..2`, ARP resolved on first TX).
- `tcping 1.1.1.1 443` — TCP handshake connected.
- `tcping 1.1.1.1 80` — TCP handshake connected.

*(Note: That earlier log printed `PING 10.0.2.2 via ExoNet V4` prior to the V5 migration work.)*
