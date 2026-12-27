# `ipc` — Inter-Process Communication Subsystem

`kernel/src/ipc/` carries the messages between the servers of the system and the calls of the kernel to them. Programs share memory through `memory/` (mmap, `exo_mem_share`), not through this module.

| Folder | What it holds |
|---|---|
| `mod.rs` | `ipc_init()`, `send_irq_notification()` |
| `core/` | `types.rs` (`MessageId`, `EndpointId`, `IpcError`), `constants.rs` |
| `channel/` | `raw.rs`: the mailboxes behind every message |
| `endpoint/` | `registry.rs`: names of the endpoints |
| `rpc/` | `raw.rs`: a request and its answer |
| `stats/` | `counters.rs`: what `exo_perf_read` shows |

A message is at most `MAX_MSG_SIZE` (240) bytes; a service envelope is 200 bytes, the last 20 of them a capability token. If the buffer of the receiver is too small, the message stays and the call returns `EMSGSIZE`. The table of names has `MAX_ENDPOINTS` entries of at most `MAX_ENDPOINT_NAME_LEN` (64) bytes.

---

### Who gets a mailbox

The table has 128 mailboxes for the whole machine, and each synchronous call needs one for its answer. Waiting opens one only for a server that `init` has announced; a process has at most `MAILBOXES_PER_PROCESS` (16) under its own number. A quarantined process can neither send nor receive.

## Local sockets (`syscall/fs_bridge/special/unix_socket/`)

The datagrams that wait are part of their socket and go with it: writing to a socket that has closed gives `ECONNREFUSED`. `sendto`/`write`/`sendmsg` and `recvfrom`/`read`/`recvmsg` use the same letters, with `msg_name`, `MSG_TRUNC`, `MSG_CTRUNC` and descriptors; a descriptor that the reader has no room for is closed. An `accept` that fails closes the connection, so the caller sees its end.

`SO_RCVTIMEO` and `SO_SNDTIMEO` end a wait with `EAGAIN` (also for `accept`). `SO_SNDBUF`/`SO_RCVBUF` bound the queue of a stream and are refused on a datagram socket; `SO_PASSCRED` is refused, as the credentials do not travel with the bytes (`SO_PEERCRED` gives those of the peer). A blocking `eventfd` read waits for the event.

A call to a server ends with `EINTR` five seconds after the caller has been killed, if the server has not answered. When a server ends, the owner of its fixed endpoint number is forgotten; the next one starts with an empty mailbox. A message other than a reply has at least the four bytes where the kernel writes the sender.

### Memory that waits

Bytes of pipes, streams and datagrams that nobody has read are counted by user (`security/shares.rs`): 64 MiB each. A server runs under a user of its own, so a program of the person cannot use up its share. The same file counts open files, memory files, local sockets, `epoll` watches, locked files and files without a name: a user has at most half of each table, and programs leave the last eighth to the servers. Over the share, writing waits or gives `EAGAIN`; an empty channel still passes one piece of at most 4 KiB.

### Questions that take long

`net_resolve` may wait 15 s for `net_policy_server`, and holds one of the 64 reply places meanwhile: 4 at a time for one program and 16 for all; the others wait their turn.

### Metrics (`exo_perf_read`)

Messages sent and received, sends that found a full mailbox (each attempt), calls to servers and those whose time ran out, and futex waits and wakes (from the futex table's own counters).

### IRQ Notification Helper

`send_irq_notification(endpoint: &IpcEndpoint, irq: u8, wave_gen: u64) -> Result<(), IpcError>` sends a bounded, non-blocking 9-byte payload (`[irq, wave_gen_le_bytes..]`) via `channel::raw::try_send_raw_nowait`.
