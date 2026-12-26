# smoltcp 0.14.0, with the repair of losses

The library as it is published (<https://crates.io/crates/smoltcp/0.14.0>, licence 0BSD), without its examples and
benches, and with these changes. `[patch.crates-io]` in the `Cargo.toml` of the project puts it in place of the other.

| What | Why |
|---|---|
| `src/socket/tcp/recovery.rs` (new) and its use in `src/socket/tcp.rs` | The remote says what it has received beyond a loss (SACK, RFC 2018). All the losses are now repaired as the congestion window allows (RFC 6675), a piece that is lost twice is seen, and after a timeout what the remote has is not sent again. Before: one loss for each round trip, then a second of silence, then everything again, whose duplicates passed for other losses. |
| Up to three ranges in the acknowledgements | One before: the remote could not repair its losses together either. |
| At least 200 ms before a timeout | One second before. Linux does the same. |
| Ten segments at the start (RFC 6928) | Two before. |
| CUBIC without the standard library, and counting all that is acknowledged | It used `powi` and `mul_add`. Most acknowledgements are for two segments: counted for one, the window grew half as fast. |
| `reset` forgets the losses, the duplicates and the congestion of the former connection | They stayed for the next one. |
| `src/rand.rs`: SipHash-2-4 of a counter, with a key of 128 bits (`Config::random_seed`) | A small generator with a state of 64 bits before: a few sequence numbers, that every connection shows, gave all those of the others. |
| Feature `assembler-max-segment-count-128` | A full router loses many packets, here and there. |

Its own tests have not been changed (but for the form of the seed, and the numbers drawn from it that two of them expect), and pass:

```bash
cargo test --lib --manifest-path libs/vendors/smoltcp/Cargo.toml
```

`servers/network_server/tests/far_and_lossy.rs` runs it on a simulated link, with delay, losses, disorder, duplicates
and a router that is full.
