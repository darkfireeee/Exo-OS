//! Commands written once for Exo-OS and for the tests, where they are compared with those of Linux.
//!
//! Only the options listed here are known. Any other one is refused: ignoring it would give a wrong
//! result without a word.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Status = Result<i32, String>;

/// Command, what follows it, and what it does.
type Tool = (&'static str, &'static str, fn(&[String], &mut Streams) -> Status);

const TOOLS: [Tool; 13] = [
    ("chmod", "MODE FILE...", chmod),
    ("cut", "-d C -f N[,N...] [FILE...]", cut),
    ("date", "[-u] [+%s | +%F | +%T]", date),
    ("env", "", env),
    ("find", "[FOLDER...] [-name PATTERN] [-type f|d]", find),
    ("head", "[-n N | -c N] [FILE...]", head),
    ("seq", "[FIRST [STEP]] LAST", seq),
    ("sleep", "SECONDS", sleep),
    ("sort", "[-n] [-r] [-u] [FILE...]", sort),
    ("tail", "[-n N | -c N] [FILE...]", tail),
    ("tee", "[-a] FILE...", tee),
    ("tr", "[-d] SET [SET]", tr),
    ("uniq", "[-c] [-d] [-u] [FILE]", uniq),
];

pub struct Streams<'a> {
    pub input: &'a mut dyn Read,
    pub output: &'a mut dyn Write,
}

/// Runs the command called `name` with the arguments of the program, and ends.
pub fn main(name: &str) -> ! {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut output = BufWriter::new(io::stdout().lock());
    let mut streams = Streams { input: &mut io::stdin().lock(), output: &mut output };
    let result = run(name, &arguments, &mut streams);
    // Nobody reads any more: as for any command, this is the end and not an error.
    let _ = output.flush();
    drop(output);
    std::process::exit(result.unwrap_or_else(|error| {
        eprintln!("{name}: {error}");
        1
    }))
}

pub fn run(name: &str, arguments: &[String], streams: &mut Streams) -> Status {
    let (_, usage, work) = TOOLS.iter().find(|tool| tool.0 == name).ok_or("unknown command")?;
    if arguments.iter().any(|argument| argument == "--help") {
        writeln!(streams.output, "usage: {name} {usage}").map_err(text)?;
        return Ok(0);
    }
    work(arguments, streams).map_err(|error| if error.is_empty() { format!("usage: {name} {usage}") } else { error })
}

fn text(error: io::Error) -> String {
    error.to_string()
}

fn at(path: &str, error: io::Error) -> String {
    format!("{path}: {error}")
}

/// Options at the start: letters alone, and letters with a value (`-n 5` or `-n5`).
struct Options {
    flags: Vec<char>,
    values: Vec<(char, String)>,
    rest: Vec<String>,
}

impl Options {
    fn read(arguments: &[String], flags: &str, with_value: &str) -> Result<Self, String> {
        let mut found = Self { flags: Vec::new(), values: Vec::new(), rest: Vec::new() };
        let mut left = arguments.iter();
        while let Some(argument) = left.next() {
            if argument == "--" {
                found.rest.extend(left.by_ref().cloned());
                break;
            }
            let Some(letters) = argument.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
                found.rest.push(argument.clone());
                continue;
            };
            for (i, letter) in letters.char_indices() {
                if with_value.contains(letter) {
                    let here = &letters[i + letter.len_utf8()..];
                    let value = if here.is_empty() { left.next().ok_or("")?.clone() } else { here.to_string() };
                    found.values.push((letter, value));
                    break;
                }
                if !flags.contains(letter) {
                    return Err(format!("unknown option -{letter}"));
                }
                found.flags.push(letter);
            }
        }
        Ok(found)
    }

    fn has(&self, flag: char) -> bool {
        self.flags.contains(&flag)
    }

    fn value(&self, letter: char) -> Option<&str> {
        self.values.iter().rev().find(|(known, _)| *known == letter).map(|(_, value)| value.as_str())
    }
}

/// Gives each file to `work`, or the input if there is none. A file that cannot be read is told,
/// and the others are still handled.
fn each_input(files: &[String], streams: &mut Streams, mut work: impl FnMut(&mut dyn BufRead, &mut dyn Write) -> io::Result<()>) -> Status {
    let mut status = 0;
    if files.is_empty() {
        work(&mut BufReader::new(&mut *streams.input), streams.output).map_err(text)?;
    }
    for file in files {
        let result = if file == "-" {
            work(&mut BufReader::new(&mut *streams.input), streams.output)
        } else {
            File::open(file).and_then(|opened| work(&mut BufReader::new(opened), streams.output))
        };
        if let Err(error) = result {
            eprintln!("{file}: {error}");
            status = 1;
        }
    }
    Ok(status)
}

/// Calls `work` with each line, its end included if it has one.
fn each_line(input: &mut dyn BufRead, mut work: impl FnMut(&[u8]) -> io::Result<bool>) -> io::Result<()> {
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if !work(&line)? {
            break;
        }
        line.clear();
    }
    Ok(())
}

fn without_end(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

/// How much `head` and `tail` keep: lines, or bytes.
fn amount(options: &Options) -> Result<(u64, bool), String> {
    let number = |value: &str| value.parse().map_err(|_| format!("'{value}' is not a number"));
    match (options.value('n'), options.value('c')) {
        (None, None) => Ok((10, true)),
        (Some(lines), None) => number(lines).map(|n| (n, true)),
        (None, Some(bytes)) => number(bytes).map(|n| (n, false)),
        _ => Err(String::new()),
    }
}

fn head(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "", "nc")?;
    let (count, lines) = amount(&options)?;
    each_input(&options.rest, streams, |input, output| {
        if !lines {
            return io::copy(&mut input.take(count), output).map(drop);
        }
        let mut left = count;
        if left == 0 {
            return Ok(());
        }
        each_line(input, |line| {
            output.write_all(line)?;
            left -= 1;
            Ok(left != 0)
        })
    })
}

fn tail(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "", "nc")?;
    let (count, lines) = amount(&options)?;
    let count = usize::try_from(count).unwrap_or(usize::MAX);
    each_input(&options.rest, streams, |input, output| {
        if !lines {
            let mut kept = VecDeque::new();
            loop {
                let block = input.fill_buf()?;
                if block.is_empty() {
                    break;
                }
                kept.extend(block);
                let size = block.len();
                input.consume(size);
                kept.drain(..kept.len().saturating_sub(count));
            }
            return output.write_all(kept.make_contiguous());
        }
        let mut kept: VecDeque<Vec<u8>> = VecDeque::new();
        each_line(input, |line| {
            kept.push_back(line.to_vec());
            if kept.len() > count {
                kept.pop_front();
            }
            Ok(true)
        })?;
        kept.iter().try_for_each(|line| output.write_all(line))
    })
}

/// Value of the number at the start of a line, for `sort -n`.
fn leading_number(line: &[u8]) -> f64 {
    let line = std::str::from_utf8(line).unwrap_or("").trim_start();
    let mut end = 0;
    let mut dot = false;
    for (i, c) in line.char_indices() {
        match c {
            '-' if i == 0 => {}
            '.' if !dot => dot = true,
            c if c.is_ascii_digit() => {}
            _ => break,
        }
        end = i + 1;
    }
    line[..end].parse().unwrap_or(0.0)
}

fn sort(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "nru", "")?;
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let status = each_input(&options.rest, streams, |input, _| {
        each_line(input, |line| {
            lines.push(without_end(line).to_vec());
            Ok(true)
        })
    })?;
    let by_number = |a: &[u8], b: &[u8]| leading_number(a).total_cmp(&leading_number(b));
    // Lines that count for the same number are then compared as text, except to remove them.
    lines.sort_by(|a, b| if options.has('n') { by_number(a, b).then_with(|| a.cmp(b)) } else { a.cmp(b) });
    if options.has('u') {
        lines.dedup_by(|a, b| if options.has('n') { by_number(a, b).is_eq() } else { a == b });
    }
    if options.has('r') {
        lines.reverse();
    }
    for line in lines {
        streams.output.write_all(&line).and_then(|()| streams.output.write_all(b"\n")).map_err(text)?;
    }
    Ok(status)
}

fn uniq(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "cdu", "")?;
    if options.rest.len() > 1 {
        return Err(String::new());
    }
    each_input(&options.rest, streams, |input, output| {
        let mut before: Option<(Vec<u8>, u64)> = None;
        let mut tell = |line: &[u8], count: u64| {
            if options.has('d') && count == 1 || options.has('u') && count > 1 {
                return Ok(());
            }
            if options.has('c') {
                write!(output, "{count:7} ")?;
            }
            output.write_all(line)?;
            output.write_all(b"\n")
        };
        each_line(input, |line| {
            let line = without_end(line);
            match &mut before {
                Some((same, count)) if same == line => *count += 1,
                _ => {
                    if let Some((line, count)) = before.replace((line.to_vec(), 1)) {
                        tell(&line, count)?;
                    }
                }
            }
            Ok(true)
        })?;
        before.map_or(Ok(()), |(line, count)| tell(&line, count))
    })
}

fn cut(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "", "df")?;
    let separator = match options.value('d').map(str::as_bytes) {
        Some([separator]) => *separator,
        None => b'\t',
        Some(_) => return Err("the separator is one character".into()),
    };
    let fields = options.value('f').ok_or("")?;
    let wanted = fields.split(',').map(|field| field.parse::<usize>().ok().filter(|&n| n > 0));
    let wanted = wanted.collect::<Option<Vec<_>>>().ok_or_else(|| format!("'{fields}' is not a list of fields"))?;
    each_input(&options.rest, streams, |input, output| {
        each_line(input, |line| {
            let line = without_end(line);
            let parts: Vec<&[u8]> = line.split(|&b| b == separator).collect();
            if parts.len() == 1 {
                output.write_all(line)?;
            } else {
                // Always in the order of the line.
                let kept: Vec<&[u8]> = parts.iter().enumerate().filter(|(i, _)| wanted.contains(&(i + 1))).map(|(_, part)| *part).collect();
                output.write_all(&kept.join(&separator))?;
            }
            output.write_all(b"\n")?;
            Ok(true)
        })
    })
}

/// The characters of a set such as `a-z` or `\n`.
fn set(description: &str) -> Result<Vec<u8>, String> {
    let mut characters = Vec::new();
    let mut left = description.bytes().peekable();
    while let Some(byte) = left.next() {
        characters.push(match (byte, left.peek()) {
            (b'\\', Some(_)) => match left.next() {
                Some(b'n') => b'\n',
                Some(b't') => b'\t',
                Some(b'\\') => b'\\',
                Some(other) => return Err(format!("unknown character \\{}", other as char)),
                None => b'\\',
            },
            _ => byte,
        });
    }
    let mut set = Vec::new();
    let mut i = 0;
    while i < characters.len() {
        match characters[i..] {
            [from, b'-', to, ..] if from <= to => {
                set.extend(from..=to);
                i += 3;
            }
            [one, ..] => {
                set.push(one);
                i += 1;
            }
            [] => break,
        }
    }
    Ok(set)
}

fn tr(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "d", "")?;
    let sets = options.rest.iter().map(|description| set(description)).collect::<Result<Vec<_>, _>>()?;
    let (from, to) = match (&sets[..], options.has('d')) {
        ([from], true) => (from, None),
        ([from, to], false) if !to.is_empty() => (from, Some(to)),
        _ => return Err(String::new()),
    };
    each_input(&[], streams, |input, output| {
        for byte in input.bytes() {
            let byte = byte?;
            match (from.iter().rposition(|&b| b == byte), to) {
                (None, _) => output.write_all(&[byte])?,
                (Some(_), None) => {}
                (Some(i), Some(to)) => output.write_all(&[to[i.min(to.len() - 1)]])?,
            }
        }
        Ok(())
    })
}

fn tee(arguments: &[String], streams: &mut Streams) -> Status {
    let options = Options::read(arguments, "a", "")?;
    let mut files = Vec::new();
    for file in &options.rest {
        let opened = File::options().create(true).write(true).append(options.has('a')).truncate(!options.has('a')).open(file);
        files.push(opened.map_err(|error| at(file, error))?);
    }
    let mut block = [0; 4096];
    loop {
        let size = streams.input.read(&mut block).map_err(text)?;
        if size == 0 {
            return Ok(0);
        }
        streams.output.write_all(&block[..size]).map_err(text)?;
        for file in &mut files {
            file.write_all(&block[..size]).map_err(text)?;
        }
    }
}

fn seq(arguments: &[String], streams: &mut Streams) -> Status {
    let numbers = arguments.iter().map(|n| n.parse::<i64>().map_err(|_| format!("'{n}' is not a whole number"))).collect::<Result<Vec<_>, _>>()?;
    let (mut now, step, last) = match numbers[..] {
        [last] => (1, 1, last),
        [first, last] => (first, 1, last),
        [_, 0, _] => return Err("the step cannot be 0".into()),
        [first, step, last] => (first, step, last),
        _ => return Err(String::new()),
    };
    while step > 0 && now <= last || step < 0 && now >= last {
        writeln!(streams.output, "{now}").map_err(text)?;
        let Some(next) = now.checked_add(step) else { break };
        now = next;
    }
    Ok(0)
}

fn sleep(arguments: &[String], _: &mut Streams) -> Status {
    let [seconds] = arguments else { return Err(String::new()) };
    let time = seconds.parse().ok().and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    std::thread::sleep(time.ok_or_else(|| format!("'{seconds}' is not a number of seconds"))?);
    Ok(0)
}

fn env(arguments: &[String], streams: &mut Streams) -> Status {
    if !arguments.is_empty() {
        return Err(String::new());
    }
    for (name, value) in std::env::vars_os() {
        writeln!(streams.output, "{}={}", name.to_string_lossy(), value.to_string_lossy()).map_err(text)?;
    }
    Ok(0)
}

fn chmod(arguments: &[String], _: &mut Streams) -> Status {
    let Some((mode, files)) = arguments.split_first().filter(|(_, files)| !files.is_empty()) else { return Err(String::new()) };
    let mode = u32::from_str_radix(mode, 8).ok().filter(|mode| *mode <= 0o7777).ok_or_else(|| format!("'{mode}' is not an octal mode"))?;
    let mut status = 0;
    for file in files {
        if let Err(error) = set_mode(file, mode) {
            eprintln!("{file}: {error}");
            status = 1;
        }
    }
    Ok(status)
}

fn set_mode(file: &str, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(file, fs::Permissions::from_mode(mode))
}

/// Only UTC: Exo-OS does not know the time zones.
fn date(arguments: &[String], streams: &mut Streams) -> Status {
    let format = match arguments {
        [] => "",
        [utc] if utc == "-u" => "",
        [format] | [_, format] if format.starts_with('+') => &format[1..],
        _ => return Err(String::new()),
    };
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "the clock is before 1970")?.as_secs();
    let (day, time) = calendar(seconds);
    match format {
        "" => writeln!(streams.output, "{day} {time} UTC"),
        "%s" => writeln!(streams.output, "{seconds}"),
        "%F" => writeln!(streams.output, "{day}"),
        "%T" => writeln!(streams.output, "{time}"),
        other => return Err(format!("unknown format '{other}'")),
    }
    .map_err(text)?;
    Ok(0)
}

fn calendar(seconds: u64) -> (String, String) {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Years start in March here: the added day of leap years is the last one.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 { (month + 3, 0) } else { (month - 9, 1) };
    let year = year_of_era + era * 400 + next;
    (format!("{year:04}-{month:02}-{day:02}"), format!("{:02}:{:02}:{:02}", rest / 3600, rest / 60 % 60, rest % 60))
}

fn find(arguments: &[String], streams: &mut Streams) -> Status {
    let first = arguments.iter().position(|argument| argument.starts_with('-')).unwrap_or(arguments.len());
    let (folders, mut tests) = arguments.split_at(first);
    let (mut name, mut kind) = (None, None);
    while let Some((test, rest)) = tests.split_first() {
        let (value, rest) = rest.split_first().ok_or("")?;
        match (test.as_str(), value.as_str()) {
            ("-name", pattern) => name = Some(pattern),
            ("-type", "f" | "d") => kind = Some(value == "d"),
            _ => return Err(format!("unknown test {test} {value}")),
        }
        tests = rest;
    }
    let mut status = 0;
    let here = [".".to_string()];
    // A list and not a recursion: folders can be very deep.
    let mut left: Vec<PathBuf> = if folders.is_empty() { &here } else { folders }.iter().rev().map(PathBuf::from).collect();
    while let Some(path) = left.pop() {
        let is_folder = match fs::symlink_metadata(&path) {
            Ok(about) => about.is_dir(),
            Err(error) => {
                eprintln!("{}: {error}", path.display());
                status = 1;
                continue;
            }
        };
        let own_name = path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy());
        if name.is_none_or(|pattern| matches(pattern.as_bytes(), own_name.as_bytes())) && kind.is_none_or(|folder| folder == is_folder) {
            writeln!(streams.output, "{}", path.display()).map_err(text)?;
        }
        if is_folder {
            match children(&path) {
                Ok(children) => left.extend(children.into_iter().rev()),
                Err(error) => {
                    eprintln!("{}: {error}", path.display());
                    status = 1;
                }
            }
        }
    }
    Ok(status)
}

fn children(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = fs::read_dir(folder)?.map(|entry| entry.map(|entry| folder.join(entry.file_name()))).collect::<io::Result<Vec<_>>>()?;
    found.sort();
    Ok(found)
}

/// `*` and `?` only.
fn matches(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n, mut star) = (0, 0, None);
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p + 1, n));
                p += 1;
            }
            Some(&c) if c == b'?' || c == name[n] => (p, n) = (p + 1, n + 1),
            _ => match star {
                Some((after, from)) => {
                    star = Some((after, from + 1));
                    (p, n) = (after, from + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn ours(name: &str, arguments: &[&str], input: &[u8]) -> (Vec<u8>, bool) {
        let arguments: Vec<String> = arguments.iter().map(|a| a.to_string()).collect();
        let mut output = Vec::new();
        let status = run(name, &arguments, &mut Streams { input: &mut &input[..], output: &mut output });
        (output, status == Ok(0))
    }

    fn linux(name: &str, arguments: &[&str], input: &[u8]) -> (Vec<u8>, bool) {
        let mut child = Command::new(name)
            .args(arguments)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The command may end before it has read everything.
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        (out.stdout, out.status.success())
    }

    #[test]
    fn same_results_as_linux() {
        let texts: [&[u8]; 8] = [
            b"",
            b"\n",
            b"one line without end",
            b"b\na\nc\na\na\n\n\nB\n",
            b"10\n9\n-3\n 2 x\n1.5\nabc\n10\n010\n",
            b"a:b:c\nno separator\n::\nx:y\n:",
            b"\xff\xfe\x00\n\x80\n\n\xff",
            "é\nà la\n\t tab\n".repeat(40).as_bytes().to_vec().leak(),
        ];
        let calls: [(&str, &[&str]); 28] = [
            ("head", &[]), ("head", &["-n", "2"]), ("head", &["-n0"]), ("head", &["-c", "5"]),
            ("tail", &[]), ("tail", &["-n", "2"]), ("tail", &["-n", "0"]), ("tail", &["-c", "7"]), ("tail", &["-c0"]),
            ("sort", &[]), ("sort", &["-r"]), ("sort", &["-u"]), ("sort", &["-n"]), ("sort", &["-ru"]),
            ("uniq", &[]), ("uniq", &["-c"]), ("uniq", &["-d"]), ("uniq", &["-u"]),
            ("cut", &["-d:", "-f2"]), ("cut", &["-d", ":", "-f", "3,1"]), ("cut", &["-f1"]),
            ("tr", &["a-c", "A-C"]), ("tr", &["-d", "a\\n"]), ("tr", &["abc", "x"]),
            ("tail", &["/nothing/here"]), ("head", &["-z9"]), ("cut", &["-f0"]), ("sort", &["-Q"]),
        ];
        for (name, arguments) in calls {
            for text in texts {
                let (ours, linux) = (ours(name, arguments, text), linux(name, arguments, text));
                assert_eq!(ours, linux, "{name} {arguments:?} on {:?}", String::from_utf8_lossy(&text[..text.len().min(60)]));
            }
        }
        for arguments in [&["5"][..], &["3", "6"], &["9", "-4", "-3"], &["2", "2", "9"], &["1", "0"], &["a"], &["1", "0", "5"]] {
            assert_eq!(ours("seq", arguments, b""), linux("seq", arguments, b""), "seq {arguments:?}");
        }
    }

    #[test]
    fn find_like_linux() {
        let folder = std::env::temp_dir().join(format!("exo-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("a/b/c")).unwrap();
        for file in ["x.txt", "a/y.txt", "a/b/z.log", "a/b/c/x.txt"] {
            fs::write(folder.join(file), "").unwrap();
        }
        let root = folder.to_str().unwrap();
        for arguments in [&[root][..], &[root, "-type", "f"], &[root, "-type", "d"], &[root, "-name", "*.txt"], &[root, "-name", "?", "-type", "d"], &["/nothing"]] {
            let sorted = |(output, status): (Vec<u8>, bool)| {
                let mut lines: Vec<String> = String::from_utf8(output).unwrap().lines().map(String::from).collect();
                lines.sort();
                (lines, status)
            };
            assert_eq!(sorted(ours("find", arguments, b"")), sorted(linux("find", arguments, b"")), "{arguments:?}");
        }
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn days_of_the_calendar() {
        for day in (0..60_000u64).step_by(97).chain([11_016, 11_017, 19_782, 19_783, 47_540, 47_541]) {
            let seconds = day * 86_400 + 3723;
            let wanted = linux("date", &["-u", "-d", &format!("@{seconds}"), "+%F %T"], b"").0;
            let (date, time) = calendar(seconds);
            assert_eq!(format!("{date} {time}\n").into_bytes(), wanted);
        }
    }
}
