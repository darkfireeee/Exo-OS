//! A program that was started from this terminal. The windows do not wait for it: it may have a question for the person that
//! looks at them (`telemetry/shield.rs`). Its output is shown at its end.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_ui::Color;

use super::{TermTab, TerminalApp};

const FG_OUT: Color = Color::rgb(0xF3, 0xF4, 0xF6);
const FG_ERR: Color = Color::rgb(0xF4, 0x3F, 0x5E);
const FG_WARN: Color = Color::rgb(0xF5, 0x9E, 0x0B);
/// Lines that are shown, of each kind.
const OUT: usize = 50;
const ERR: usize = 16;

#[derive(Default)]
struct Pipe {
    content: Vec<u8>,
    is_closed: bool,
}

pub(crate) struct Running {
    child: Child,
    out: Arc<Mutex<Pipe>>,
    err: Arc<Mutex<Pipe>>,
    has_ended: Option<Instant>,
}

/// Reads until the end, or until there is more than what is shown: the pipe is closed then, and who still writes to it ends.
fn read(pipe: Option<impl Read + Send + 'static>) -> Arc<Mutex<Pipe>> {
    const MOST: u64 = 64 * 1024;
    let all = Arc::new(Mutex::new(Pipe::default()));
    let its = Arc::clone(&all);
    std::thread::spawn(move || {
        let mut content = Vec::new();
        // What was read before an error is shown.
        let _whole = pipe.map(|pipe| pipe.take(MOST).read_to_end(&mut content));
        *its.lock().unwrap_or_else(PoisonError::into_inner) = Pipe { content, is_closed: true };
    });
    all
}

impl Running {
    /// `cwd`: the folder that the terminal shows.
    pub(crate) fn start(program: &str, args: &[&str], cwd: &str) -> std::io::Result<Self> {
        let mut child = Command::new(program).args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (out, err) = (read(child.stdout.take()), read(child.stderr.take()));
        Ok(Self { child, out, err, has_ended: None })
    }

    /// Whether it has ended, and all that it has written was read. A program that it has left behind may keep the pipes open:
    /// nobody waits long for that one.
    fn is_over(&mut self) -> bool {
        const LAST_WORDS: Duration = Duration::from_secs(1);
        if self.has_ended.is_none() && !matches!(self.child.try_wait(), Ok(None)) {
            self.has_ended = Some(Instant::now());
        }
        let is_closed = |pipe: &Mutex<Pipe>| pipe.lock().unwrap_or_else(PoisonError::into_inner).is_closed;
        self.has_ended.is_some_and(|end| end.elapsed() > LAST_WORDS || is_closed(&self.out) && is_closed(&self.err))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.has_ended.is_none() && self.child.kill().is_ok() {
            // It is dead: nothing is left of it after this.
            let _its_status = self.child.wait();
        }
    }
}

impl TermTab {
    fn look_at_the_program(&mut self) -> bool {
        if !self.running.as_mut().is_some_and(Running::is_over) {
            return false;
        }
        let Some(running) = self.running.take() else { return false };
        for (pipe, most, color) in [(&running.out, OUT, FG_OUT), (&running.err, ERR, FG_ERR)] {
            let content = std::mem::take(&mut pipe.lock().unwrap_or_else(PoisonError::into_inner).content);
            for line in String::from_utf8_lossy(&content).lines().take(most) {
                self.push_line(line, color);
            }
        }
        true
    }

    /// Ctrl+C. `false`: nothing was running.
    pub(crate) fn stop_the_program(&mut self) -> bool {
        let was_running = self.running.take().is_some();
        if was_running {
            self.push_line("^C  Stopped", FG_WARN);
        }
        was_running
    }
}

impl TerminalApp {
    /// `true`: there is something new to show.
    pub(crate) fn look_at_the_programs(&mut self) -> bool {
        self.tabs.iter_mut().fold(false, |is_new, tab| tab.look_at_the_program() | is_new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(app: &mut TerminalApp) {
        let start = Instant::now();
        while !app.look_at_the_programs() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_program_runs_beside_the_windows() {
        let mut app = TerminalApp::new("/tmp");
        app.tabs[0].lines.clear();
        app.tabs[0].running = Some(Running::start("/bin/sh", &["-c", "echo one; pwd >&2"], "/usr").unwrap());
        wait(&mut app);
        assert_eq!(app.tabs[0].lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>(), ["one", "/usr"]);
        assert!(!app.look_at_the_programs() && !app.tabs[0].stop_the_program());
        // One that writes without end is cut, one that does nothing without end is stopped by the person.
        app.tabs[0].running = Some(Running::start("/bin/sh", &["-c", "while echo x; do :; done"], "/").unwrap());
        wait(&mut app);
        app.tabs[0].running = Some(Running::start("/bin/sh", &["-c", "sleep 1000"], "/").unwrap());
        assert!(!app.look_at_the_programs() && app.tabs[0].stop_the_program() && app.tabs[0].running.is_none());
    }
}
