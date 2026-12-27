# File Tokens — A Program Has What It Was Given

> **Source of truth:** `kernel/src/security/capability/{files,questions}.rs`, `kernel/src/syscall/fs_bridge/rights.rs`, `servers/exosh/src/rights.rs`, `servers/exo_shield/src/decisions.rs`, `servers/exo_compositor/src/desktop/dialogs.rs`.

A person has every right on their own files. A program that they start does not: it has the files that the command names, those that it makes, and nothing else. For the rest it waits, and the person is asked.

```text
$ exosh job.sh named
seen

job.sh wants to read /home/user/box/secret
  [y] yes  [f] and all of /home/user/box  [a] always, all of /home/user/box  [N] no: no
cat: errno -13
```

---

## 1. Who Has What

| What runs | Its files |
| :--- | :--- |
| The shell of the console, the desktop | all those of the person: they are what a person works with |
| A command of the system (`cat`, `rm`, `cp`…) | those that its words name. `cat a` reads `a`; `rm a` may remove it; `cp a b` reads `a` and makes or changes `b`. `ls`, `find`, `grep` and `tree` read the folder where one is, if they name no other |
| A script (`exosh file`) | what its arguments name, to read. Each command in it has at most what the script has |
| Any other program | what its arguments name: to read what is there, and to make what is not |
| A server | its own rights, by its user and its levels |

Everybody has the files of the system (the levels protect them), a place in `/tmp` and `/var/tmp` for new files, and every file that they have made. Whether a file is there is no secret. A file that the shell opens (`program < file`) or that another program hands over (`SCM_RIGHTS`) is given by that.

A program of the system is one of its image. One that the administrator adds (`admin programs cp …`) is protected like the others, and nobody has said that it is good: it gets a list, `exo_shield` reads it before it starts, and it does not keep the token of the administrator.

## 2. How It Is Kept

- The list is in the kernel, one for each program (`pcb.given_files`), and is closed when the program starts. A copy of the program (`fork`) has the same one.
- It only gets shorter: a program gives at most what it has to what it starts. `exo_files(BEGIN)` in a program that has a list makes a smaller one, 32 times at most; what goes further has nothing.
- Each door asks: open, create, rename, link, remove, truncate, `chmod`, dates, folders, sockets, sticks, and the native calls of ExoFS. The path is the real one, once links and `..` are followed.
- To move a file, one needs to change it: nothing goes from a folder that is closed into one that is open.
- A program that did not come with the system only sends signals to what was started with it.

The rights are `READ`, `CHANGE` (the content, the name and the rights) and `MAKE` (only something that is not there). `CHANGE` does not give `READ`.

## 3. Questions

1. The call gives up before it has touched anything, and the program waits.
2. `exo_shield` looks first: a person may have answered for ever.
3. Otherwise all that was started with it is stopped, and whoever has started it shows the question: the shell, or a window of the desktop.
4. The answer goes to the program and to those that have started it, and the call begins again.

Of a folder, yes gives the names that are in it, and not the files. The next answer gives all of them.

An answer only counts after 0.7 second without any key: whoever is typing a word that a program has asked for has not read the question.

After three times no, a program is not heard any more: everything else is refused at once. What the administrator starts never asks, since nobody would see it. The native calls of ExoFS do not ask either: they are refused.

**For ever** is for one content: the hash of the program or of the script, and of what has started it. Another script with the same name asks again, and so does a program that somebody has put in the place of one that a script starts. The answers are in `/var/lib/shield/decisions`, that only `exo_shield` reads and writes.

```text
$ exo rights
  1  keep.sh          3f0c91aa  may read all that is in /home/user/box/docs
exo rights forget NUMBER takes it back
```

## 4. What It Does Not Do

- The network has its own rules (`NetGrant`, `pledge`): a program that may read a file and go out may send it. `exo_shield` watches for that.
- A program sees whether a file is there, its size and its dates.
- On a system made for tests, where the session belongs to `root`, nothing is limited.
- A program may draw a false question. Its answer is worth nothing, but a password typed in it is lost.

## 5. Tests

```bash
cargo test --manifest-path kernel/Cargo.toml --lib capability::
```

`VAR-50` closes a program in and has it push 45 doors, then checks that it still has what it was given. `scripts/qemu/run_given_files_check.py` has a person who answers: scripts, programs that were added, answers for ever, and a restart.
