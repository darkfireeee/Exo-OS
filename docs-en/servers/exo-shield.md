# `exo_shield` — Who Looks for a Hole (Endpoint `10`)

> **Source of truth:** `servers/exo_shield/src/{main,judge}.rs`, `kernel/src/security/shield_feed.rs`, `kernel/src/syscall/table/ipc/security_ops.rs`, `servers/exosh/src/builtins/exo/shield.rs`.

The kernel refuses: `exo_shield` protects no file and no message by itself. But a refusal is only told to the program that gets it. This server remembers who insists, takes its rights from a program that looks for a hole, and keeps a list that people can read.

The rules are few and written in one file, so that an alert can say which one was broken. Earlier versions had a virus scanner, a firewall and a model trained on made-up data: none of them ever received anything to look at. They were removed.

---

## 1. What It Hears

The kernel keeps a list of 256 events, that the server empties five times a second (`SYS_EXO_SHIELD_DRAIN`). One program never takes more than 8 to 64 places of it, depending on how serious the event is, so that noise does not hide the others.

| Event | Points |
| :--- | ---: |
| It wanted a file that is not its own | 1 |
| It wanted to change a file of the system | 1 (10 if it is confined) |
| It used a call that it had given up (`pledge`) | 10 |
| It wrote to a server that does not listen to it | 10 |
| It wanted to run data as code, or a program that is not on the signed list | 10 |
| It used the key of another client of `crypto_server` | 10 |
| It got no answer from 24 different doors (address and port) in 10 seconds | 30 |
| Its children got no answer from 48 different doors in 10 seconds | 30 |
| 10 of its children died of a bad address in one minute: it guesses addresses | 30 |
| It starts with a connection as its keyboard and its screen | 30 |

A point is forgotten each second. A program that is wrong about its rights once in a while never has enough of them.

## 2. What It Does

| Points | A program | A server | The shell of the console, the desktop, `init`, the router |
| ---: | :--- | :--- | :--- |
| 1 | an alert | an alert | an alert |
| 30 | **confined**: every call is refused, but for its end | an alert | an alert |
| 50 | **stopped** | **stopped**, and `init` starts it again | an alert |

A confined program is refused everything: those refusals do not count any more, or it would be stopped at once and nobody could release it.

The number of a process serves again. The kernel tells when one ends, and everything about it is forgotten; its alerts stay, marked as over.

## 3. For People

```text
$ exo shield
1 programs confined, 31 refusals heard, 0 lost
    2 s ago    104 scanner          tries every door of the network (1), CONFINED
$ admin release 104
```

`admin release` asks for the password of the administrator. `init` checks it, and is the only one that `exo_shield` obeys.

| `msg_type` | From | Answer (`status: i64`, `data: [u8; 56]`) |
| ---: | :--- | :--- |
| `1` `SHIELD_STATUS` | `init`, `exosh`, `exo_compositor` | alerts, confined programs, events heard, events lost, time |
| `2` `SHIELD_LINE` | the same | the alert of this rank, the newest first (`judge::Alert`) |
| `3` `SHIELD_RELEASE` | `init` | none |

The kernel says who asks: there is no token to steal.

## 4. What It Does Not Do

- A program that relays a connection to a shell through pipes is not seen: only one that gives the connection itself.
- A program that starts others that leave it (their parent ends) has its doors counted for each of them, not together.
- It knows nothing about the content of files nor of connections.

## 5. ExoPhoenix

`subscription.rs` and `restore_sequence.rs` hold the time that each wave of a restart may take. `tools/check_phoenix_strata.py` checks them.

## 6. Tests

```bash
cargo test -p exo-shield --lib          # the rules, and attacks on them
```

`VAR-47` (`doors`) has a program try closed ports on the running system, next to another one whose server is only away.
