//! The same words must give the same arguments as in the `sh` of the machine that runs the tests.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use exo_shell::{expand, parse, Error, Link, Node, Target};

struct Folder(PathBuf);

impl expand::World for Folder {
    fn variable(&self, name: &str) -> Option<String> {
        Some(match name {
            "X" => "a  b",
            "Y" => "*",
            "S" => " c ",
            "Q" => "'\"",
            _ => return None,
        }
        .into())
    }

    fn names(&self, directory: &str) -> Option<Vec<String>> {
        let entries = std::fs::read_dir(self.0.join(directory)).ok()?;
        entries.map(|entry| entry.ok()?.file_name().into_string().ok()).collect()
    }

    fn is_directory(&self, path: &str) -> Option<bool> {
        std::fs::metadata(self.0.join(path)).ok().map(|about| about.is_dir())
    }
}

fn folder(name: &str) -> Folder {
    let folder = std::env::temp_dir().join(format!("exo-shell-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("d")).unwrap();
    for closed in ["bc", "bd"] {
        std::fs::create_dir(folder.join(closed)).unwrap();
        std::fs::write(folder.join(closed).join("a"), "").unwrap();
    }
    for name in ["a", "b", "ab", "abc", ".h", "d/a", "d/x y"] {
        std::fs::write(folder.join(name), "").unwrap();
    }
    // Whoever is not root cannot list the first one, nor even look for a file in the second one.
    std::fs::set_permissions(folder.join("bc"), std::fs::Permissions::from_mode(0o111)).unwrap();
    std::fs::set_permissions(folder.join("bd"), std::fs::Permissions::from_mode(0)).unwrap();
    Folder(folder)
}

fn remove(folder: Folder) {
    for closed in ["bc", "bd"] {
        std::fs::set_permissions(folder.0.join(closed), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::remove_dir_all(&folder.0).unwrap();
}

/// What `sh` gives, `None` if it refuses the line.
fn sh(line: &str, folder: &Path) -> Option<Vec<String>> {
    let script = format!("X='a  b'; Y='*'; S=' c '; Q=\"'\\\"\"; set -- x {line}\nshift; for a; do printf '%s\\001' \"$a\"; done");
    let out = Command::new("sh").arg("-c").arg(script).current_dir(folder).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    out.status.success().then(|| text.split_terminator('\x01').map(String::from).collect())
}

fn ours(line: &str, folder: &Folder) -> Result<Vec<String>, Error> {
    let steps = parse(&format!("x {line}"))?;
    let [step] = &steps[..] else { panic!("{line:?}: {steps:?}") };
    let Node::Command(command) = &step.pipeline[0] else { panic!("{line:?}: {steps:?}") };
    Ok(expand::many(&command.words[1..], folder))
}

struct Dice(u64);

impl Dice {
    fn next(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % sides
    }
}

#[test]
fn words_are_those_of_sh() {
    const PIECES: [&str; 24] = [
        "a", "b", "c", " ", " ", "*", "?", "'", "\"", "\\", "$X", "$Y", "${S}", "$Q", "$None", "[ab]", "[!a]", "d/", ".", "$",
        "'*'", "\"$X\"", "[a-c]", "=",
    ];
    let folder = folder("words");
    let mut dice = Dice(7);
    let (mut same, mut refused) = (0, 0);
    for _ in 0..1500 {
        let line: String = (0..1 + dice.next(9)).map(|_| PIECES[dice.next(PIECES.len())]).collect();
        // The number of the process, and the last status, are not those of `sh`.
        if line.contains("$$") || line.contains("$?") {
            continue;
        }
        match (ours(&line, &folder), sh(&line, &folder.0)) {
            // Some shells still find `.` and `..` with a pattern: `rm -r .*` removes the parent.
            (_, Some(sh)) if sh.iter().any(|word| word.ends_with("..") && !line.contains("..")) => {}
            (Ok(ours), Some(sh)) => {
                assert_eq!(ours, sh, "{line:?}");
                same += 1;
            }
            (Err(Error::Unfinished), None) => refused += 1,
            // `sh` takes a `\` at the very end for itself, and our line goes on.
            (Err(Error::Unfinished), Some(_)) if line.ends_with('\\') => refused += 1,
            (ours, sh) => panic!("{line:?}: {ours:?} here, {sh:?} in sh"),
        }
    }
    assert!(same > 500 && refused > 100, "{same} lines compared, {refused} refused");
    remove(folder);
}

#[test]
fn folders_that_this_user_cannot_read() {
    let folder = folder("closed");
    std::os::unix::fs::symlink("nothing", folder.0.join("link")).unwrap();
    for line in ["*/", "*/a", "b*/a", "bc/*", "bd/*", "b?/", "b?/a/", "l*", "link*/", "*/nothing", "d/*", "./*/a", "b[cd]/[a]", "*/../a"] {
        assert_eq!(ours(line, &folder).ok(), sh(line, &folder.0), "{line:?}");
    }
    remove(folder);
}

#[test]
fn nonsense_never_breaks_the_shell() {
    const PIECES: [&str; 30] = [
        "if", "then", "fi", "else", "elif", "while", "do", "done", "for", "in", "{", "}", ";", "&&", "||", "|", "&", "\n", ">", "<",
        "2>", "2>&1", ">>", "a", "$x", "'", "\"", "#", "a=b", " ",
    ];
    let mut dice = Dice(11);
    let mut good = 0;
    for _ in 0..200_000 {
        let line: String = (0..dice.next(16)).map(|_| [PIECES[dice.next(PIECES.len())], " "][..1 + dice.next(2)].concat()).collect();
        good += usize::from(parse(&line).is_ok());
    }
    assert!(good > 1000);
    // Neither does a script made to exhaust the stack.
    for block in ["{ ", "if ", "while ", "for a in b; do "] {
        assert!(parse(&block.repeat(100_000)).is_err());
    }
    assert!(parse(&"a | ".repeat(100_000)).is_err());
    assert!(expand::matches(&"*a".repeat(40), &"a".repeat(80)) && !expand::matches(&"*a".repeat(40), &"b".repeat(5000)));
}

#[test]
fn a_script_is_understood() {
    let text = "
        # A comment, then a loop.
        for f in *.log 'b c'; do
            if grep -q error \"$f\" && true; then echo \"$f\" >> bad 2>&1
            elif false; then :
            else rm $f; fi
        done | sort > out &
        A=1 B= run < in || { echo no; exit 3; }
        while true; do sleep 1; done; until false
        do echo; done";
    let steps = parse(text).unwrap();
    assert_eq!(steps.len(), 5);
    assert!(steps[0].background && steps[0].pipeline.len() == 2);
    let Node::For { name, values, body } = &steps[0].pipeline[0] else { panic!() };
    assert_eq!((name.as_str(), values.len(), body.len()), ("f", 2, 1));
    let Node::If(branches, otherwise) = &body[0].pipeline[0] else { panic!() };
    assert_eq!((branches.len(), branches[0].0.len(), otherwise.len()), (2, 2, 1));
    assert_eq!(branches[0].0[1].link, Link::IfOk);
    let Node::Command(echo) = &branches[0].1[0].pipeline[0] else { panic!() };
    assert_eq!(echo.redirections.len(), 2);
    assert_eq!(echo.redirections[1].target, Target::Same(1));
    let Node::Command(run) = &steps[1].pipeline[0] else { panic!() };
    assert_eq!((run.assignments.len(), run.words.len()), (2, 1));
    assert_eq!(steps[2].link, Link::IfFailed);
}

#[test]
fn what_is_not_known_is_refused() {
    for line in ["echo $(date)", "echo `date`", "cat << end", "f() { a; }", "echo ${x:-1}", "case a in a) b;; esac", "! true", "(a)"] {
        assert!(matches!(parse(line), Err(Error::Unsupported(_) | Error::Unexpected(_))), "{line}");
    }
    for line in ["if true", "echo 'a", "echo \"a", "a &&", "a |", "for x in 1 2", "{ a;", "while a; do b", "a >"] {
        assert_eq!(parse(line), Err(Error::Unfinished), "{line}");
    }
    for line in ["; a", "a || ; b", "fi", "then", "if ; then a; fi", "a > > b", "for 1 in a; do b; done", "do"] {
        assert!(matches!(parse(line), Err(Error::Unexpected(_))), "{line}: {:?}", parse(line));
    }
}
