# `exo_shield` — What Programs Do With Their Rights (Endpoint `10`)

> **Source of truth:** `servers/exo_shield/src/{main,judge,conduct,learned,rules}.rs`, `kernel/src/security/{shield_feed.rs,activity/}`, `kernel/src/syscall/table/ipc/security_ops.rs`, `servers/exosh/src/builtins/exo/shield.rs`, `config/exoshield/rules`, `tools/ngav/`.

The kernel refuses what a program has no right to. That is not enough: whoever takes the files of a person hostage uses the rights of that person, and is refused nothing. `exo_shield` looks at four things:

| Layer | What it looks at | What it does |
| :--- | :--- | :--- |
| Refusals (`judge.rs`) | Who insists on what they may not do | Alert, confine, stop |
| Conduct (`conduct.rs`) | What each command does with the files and the network | Holds it, and a person decides |
| Model (`learned.rs`) | The same counts, for mixtures that no rule names | Holds it, and a person decides |
| Content (`rules.rs`) | Files that programs write, against rules that are signed with the system | Closes the file to everybody |

Nothing is ever deleted without a person: a program is held where it is, and a file is closed where it is.

---

## 1. Conduct

The kernel counts what each command does, with all that it starts (`activity/stories`): one command typed in the shell or started from the desktop is one *story*. Files that it reads, changes, makes, removes or renames; bytes that it sends; and files that it spoils.

**Spoiled** is decided from three small pieces of a file, before and after (`activity/shape.rs`). Two of them are at places that no program can guess, so nobody knows which part of a file is safe to encrypt. A text, a known format or a table that becomes noise is spoiled. So is a file that becomes letters without a space (base64), a picture that has lost its end, and one that is emptied. A file belongs to the story that has made it: a program does what it wants with its own.

After six files, and each time that twice as much was sent, the next call of the story waits until `exo_shield` has looked (600 ms at most). The program does not outrun the look.

| It is held when | |
| :--- | :--- |
| It has made 6 files unreadable, by whatever way | `TakesHostages` |
| It has emptied 10 files | `Destroys` |
| It has read 12 files or more, and sent a good part of them | `SendsFilesAway` |
| The model says so | `LooksLikeAnAttack`, with the count that weighs the most |

**Files come back.** The kernel keeps what each file was before the story changed it (`activity/before.rs`), with its owner and its levels, as long as the command lasts: 4 MiB for one file, 16 MiB for one story, 64 MiB for all. `exo shield end` puts them back where they were.

**The machine may stop before a person has answered.** ExoFS saves everything in one step. The copies of what is lost go in the same step (`activity/on_disk.rs`): after a power cut, either the files are good, or their copies are there. After the start, `exo shield` shows the command again, held as before, and its files come back in the same way. A command that had only spoiled a file or two, and was not held, was doing its work: its copies are dropped.

A file that somebody has written again since is not lost either: the former one comes back beside it, as `name.before`. At most 16 commands wait at the same time. The next one is ended at once and its files come back, so that none of those that wait is forgotten because of others.

## 2. The Model

Forty trees of three questions, whole numbers only. They were trained on commands that have really run in Exo-OS, good and bad, and not on made-up figures. Judged on commands that it had not seen, it finds 99 % of the attacks, where the rules alone find 61 %, and holds none of 5 370 honest commands. The rules hold 15 of them: programs that had read many files of a person and then sent as much, from elsewhere. Of a kind of honest work that it has never seen, the model holds 26 in 1 433; rules and model together find 75 % of a kind of attack that the model has never seen, from what had been done when it was stopped. Nobody is held for less than six files harmed or 32 KiB sent. `tools/ngav/README.md` says how to collect traces and to train again.

## 3. Content

`config/exoshield/rules` is a text: a name, what it is about, and pieces of text or of bytes, of which so many are needed. It is signed with the other settings; on a signed system, a changed file is refused. A file that a program has written is read a moment after it is closed. A program that does not come with the system waits for that before it starts.

A dangerous file gets levels that nobody has (`TopSecret`, `Untrusted`): it cannot be opened nor started, whatever its mode, also after a restart. It can still be removed.

## 4. Refusals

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

| Points | A program | A server | The shell of the console, the desktop, `init`, the router |
| ---: | :--- | :--- | :--- |
| 1 | an alert | an alert | an alert |
| 30 | **confined**: every call is refused, but for its end | an alert | an alert |
| 50 | **stopped** | **stopped**, and `init` starts it again | an alert |

A confined program is refused everything: those refusals do not count any more, or it would be stopped at once and nobody could release it. The number of a process serves again: the kernel tells when one ends, and everything about it is forgotten. Its alerts stay, marked as over.

## 5. For People

```text
$ exo shield
1 programs held or confined, 0 refusals heard, 0 lost
    2 s ago     94 unknown-tool     was turning files into noise, as those who ask for a ransom (1), HELD
admin release NUMBER lets a program go on, exo shield end NUMBER ends it and gives the files back
$ exo shield end 94
6 files given back
```

| Command | Who | |
| :--- | :--- | :--- |
| `exo shield` | anybody at the console | what was seen, and what is held |
| `exo shield activity` | the same | what each command has done, whether anything is wrong with it or not |
| `exo shield scan PATH` | the same | looks at a file, or at a whole folder, with the rights of the person |
| `exo shield end NUMBER` | the same | ends what is held, and gives the files back |
| `admin release NUMBER` | the password of the administrator | lets it go on: it is not asked about again |
| `admin release NUMBER always` | the same | and it is never held for that reason again: this program or this script, by its hash, and no other. For another reason, it is |
| `admin release PATH` | the same | opens a file again, that was closed for what it holds. The answer is kept for this content and no other: with one more letter, the file is closed again. Refused while a program still writes in it |
| `exo rights`, `exo rights forget NUMBER` | anybody at the console | what programs were given for ever, and takes it back |

At the desktop, a window says which program is held and why, with a button that ends it and gives the files back; the settings keep the list.

Each verdict is also a line of the journal, that is kept on the disk (`admin log`).

| `msg_type` | From | Answer (`status: i64`, `data: [u8; 56]`) |
| ---: | :--- | :--- |
| `1` `SHIELD_STATUS` | `init`, `exosh`, `exo_compositor` | alerts, programs held, events heard, events lost, time |
| `2` `SHIELD_LINE` | the same | the alert of this rank, the newest first (`judge::Alert`) |
| `3` `SHIELD_RELEASE` | `init` | none |
| `4` `SHIELD_RULE` | `init`, `exosh`, `exo_compositor` | the name of a rule |
| `5` `SHIELD_LOOK` | `exosh` | whether an open file is dangerous, and for which rule |
| `6` `SHIELD_END` | `exosh`, `exo_compositor` | how many files are back, and how many could not be |
| `7` `SHIELD_STORY` | `init`, `exosh`, `exo_compositor` | what one command has done |
| `8` `SHIELD_QUESTION` | `exosh`, `exo_compositor` | a program that wants a file (see [File Tokens](../security/file-tokens.md)), in pieces of 56 bytes |
| `9` `SHIELD_ANSWER` | the same | what the person has said |
| `10` `SHIELD_DECISION` | the same | an answer that is kept, in pieces |
| `11` `SHIELD_FORGET` | the same | whether it was taken back |

The kernel says who asks: there is no token to steal.

## 6. What It Does Not Do

- A backup program looks like a theft: it reads everything and sends it. It is held once, and `admin release NUMBER always` settles it for this program. For a command of the system, that everybody may use for anything, there is no such answer.
- A picture that becomes another noise, and keeps its beginning and its end, is not counted as spoiled. Its former content is kept all the same.
- A file of a USB stick is known by its name, and only kept up to 1 MiB.
- Copies of the files of a stick are in memory only. On the disk of the system they take at most seven parts out of eight of the room.
- The model has learned from the commands of a test bench, not from years of use.
- A program that relays a connection to a shell through pipes is not seen: only one that gives the connection itself.
- Rules find known things. A new program that is not in them is only judged by what it does.

## 7. ExoPhoenix

`subscription.rs` and `restore_sequence.rs` hold the time that each wave of a restart may take. `tools/check_phoenix_strata.py` checks them.

## 8. Tests

```bash
cargo test -p exo-shield --lib          # the rules, the model, and attacks on them
```

```bash
python3 scripts/qemu/run_ngav_check.py --iso target/verify/compat.iso --disk target/verify/compat-disk.img
```

The second one runs 27 attacks on a machine, four of them on a stick, with the only rights of whoever starts them, and checks that the files are back. It also cuts the power before a person has answered, three times. `VAR-47` (`doors`) has a program try closed ports next to another one whose server is only away.
