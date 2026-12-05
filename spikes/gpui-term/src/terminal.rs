use super::{BG, CH, CW, FG, indexed};
use alacritty_terminal::{
    Term,
    event::{Event, EventListener, WindowSize},
    grid::Dimensions,
    index::{Column, Line},
    term::Config,
    vte::ansi::{Processor, Rgb},
};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

#[derive(Clone, Copy, PartialEq)]
pub struct Size(pub u16, pub u16);
impl Dimensions for Size {
    fn columns(&self) -> usize {
        self.0.into()
    }
    fn screen_lines(&self) -> usize {
        self.1.into()
    }
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
}
impl Size {
    fn pty(self) -> PtySize {
        PtySize {
            cols: self.0,
            rows: self.1,
            pixel_width: self.0.saturating_mul(CW as u16),
            pixel_height: self.1.saturating_mul(CH as u16),
        }
    }
}

/// What a pane runs on its PTY.
#[derive(Clone, Copy)]
pub enum Program<'a> {
    /// `$SHELL`, else `/bin/sh`.
    Shell,
    /// `cat -- FILE`, for the throughput benchmark.
    Cat(&'a str),
    /// A shell command line, for example `roomia --room R lead claude2`.
    Command(&'a str),
}

/// Variables that would make a program think it runs inside the terminal that launched us.
const FOREIGN_TERMINAL_VARS: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "COLORTERM",
    "VTE_VERSION",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_LOG",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SESSION",
    "ITERM_SESSION_ID",
    "WT_SESSION",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "COLUMNS",
    "LINES",
];

impl Program<'_> {
    fn command(self) -> CommandBuilder {
        let mut command = match self {
            Program::Shell => {
                CommandBuilder::new(std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()))
            }
            Program::Cat(file) => {
                let mut cat = CommandBuilder::new("cat");
                cat.arg("--");
                cat.arg(file);
                cat
            }
            Program::Command(line) => {
                // The shell stays as session leader and parent, as in a terminal emulator where
                // the user types the command: `sh -c` would otherwise exec a single command, which
                // would then lead its own session with this app as its parent.
                let mut sh = CommandBuilder::new("/bin/sh");
                sh.arg("-c");
                // Ctrl+C signals the whole foreground group, the shell included. A shell with no
                // INT trap re-raises SIGINT on itself after a child dies of it, so the pane would
                // end with "signal Interrupt" instead of the child's status. A no-op trap keeps
                // the shell alive to run `exit $?` and, unlike `trap ''`, is reset on exec, so the
                // command still gets the default SIGINT action.
                sh.arg(format!("trap : INT\n{line}\nexit $?"));
                sh
            }
        };
        command.cwd(std::env::current_dir().expect("working directory"));
        for var in FOREIGN_TERMINAL_VARS {
            command.env_remove(var);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command
    }
}

/// Wakes the UI when a pane has new output: one message per clean-to-dirty transition.
#[derive(Clone)]
pub struct Wake {
    dirty: Arc<AtomicBool>,
    tx: UnboundedSender<()>,
}
impl Wake {
    pub fn new() -> (Self, UnboundedReceiver<()>) {
        let (tx, rx) = unbounded();
        let dirty = Arc::default();
        (Self { dirty, tx }, rx)
    }
    fn wake(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.tx.unbounded_send(());
        }
    }
    /// Called by the UI before it reads the panes, so later output wakes it again.
    pub fn clear(&self) {
        self.dirty.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct Input(Arc<Mutex<Box<dyn Write + Send>>>);
impl Input {
    pub fn send(&self, bytes: &[u8]) {
        let mut writer = self.0.lock().unwrap();
        if let Err(err) = writer.write_all(bytes).and_then(|_| writer.flush()) {
            eprintln!("PTY write failed: {err}");
        }
    }
}

/// Collects the terminal's requests while the parser holds the lock; `replies` answers them
/// after parsing, so a PTY write never runs under the lock.
#[derive(Clone, Default)]
pub struct Listener(Arc<Mutex<Vec<Event>>>);
impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if matches!(
            event,
            Event::PtyWrite(_)
                | Event::ColorRequest(..)
                | Event::TextAreaSizeRequest(_)
                | Event::ClipboardStore(..)
        ) {
            self.0.lock().unwrap().push(event);
        }
    }
}

fn rgb(color: u32) -> Rgb {
    let [_, r, g, b] = color.to_be_bytes();
    Rgb { r, g, b }
}

/// The color a dynamic-color query (OSC 4/10/11/12) reports when the program has not set one.
fn default_color(index: usize) -> Rgb {
    match index {
        0..=255 => rgb(indexed(index as u8)),
        257 => rgb(BG),
        _ => rgb(FG),
    }
}

/// Parse `bytes` and answer the queries they contain: CSI 6n and 5n, DA1/DA2, kitty `CSI ? u`,
/// DECRQM, OSC 4/10/11/12 and CSI 14/18 t. Returns the reply bytes and any OSC 52 copy.
pub fn advance(
    term: &Mutex<Term<Listener>>,
    parser: &mut Processor,
    listener: &Listener,
    bytes: &[u8],
) -> (Vec<u8>, Option<String>) {
    let mut term = term.lock().unwrap();
    parser.advance(&mut *term, bytes);
    let mut out = Vec::new();
    let mut copied = None;
    for event in std::mem::take(&mut *listener.0.lock().unwrap()) {
        match event {
            Event::PtyWrite(text) => out.extend(text.into_bytes()),
            Event::ColorRequest(index, format) => {
                let color = term.colors()[index].unwrap_or_else(|| default_color(index));
                out.extend(format(color).into_bytes());
            }
            Event::TextAreaSizeRequest(format) => out.extend(
                format(WindowSize {
                    num_lines: term.screen_lines() as u16,
                    num_cols: term.columns() as u16,
                    cell_width: CW as u16,
                    cell_height: CH as u16,
                })
                .into_bytes(),
            ),
            Event::ClipboardStore(_, text) => copied = Some(text),
            _ => {}
        }
    }
    (out, copied)
}

pub fn new_term(size: Size, listener: Listener) -> Term<Listener> {
    let config = Config {
        kitty_keyboard: true,
        ..Config::default()
    };
    Term::new(config, &size, listener)
}

pub struct Pane {
    pub term: Arc<Mutex<Term<Listener>>>,
    pub input: Input,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    pub eof: Arc<AtomicBool>,
    /// Count of PTY reads parsed so far, for keypress-to-glyph latency.
    pub reads: Arc<AtomicU64>,
    /// Text the program copied with OSC 52, waiting for the UI to put it on the clipboard.
    pub copied: Arc<Mutex<Option<String>>>,
    pub spawned: Instant,
    size: Size,
}
impl Pane {
    pub fn new(wake: Wake, program: Program) -> Self {
        let size = Size(80, 24);
        let pair = native_pty_system().openpty(size.pty()).expect("open PTY");
        let spawned = Instant::now();
        let child = pair
            .slave
            .spawn_command(program.command())
            .expect("spawn program");
        drop(pair.slave);
        let input = Input(Arc::new(Mutex::new(pair.master.take_writer().unwrap())));
        let listener = Listener::default();
        let term = Arc::new(Mutex::new(new_term(size, listener.clone())));
        let state = term.clone();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let eof = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicU64::new(0));
        let copied = Arc::new(Mutex::new(None));
        let (done, counter, clipboard, replies) =
            (eof.clone(), reads.clone(), copied.clone(), input.clone());
        thread::spawn(move || {
            let mut parser: Processor = Processor::new();
            let mut buf = [0; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let (reply, copy) = advance(&state, &mut parser, &listener, &buf[..n]);
                        if !reply.is_empty() {
                            replies.send(&reply);
                        }
                        if copy.is_some() {
                            *clipboard.lock().unwrap() = copy;
                        }
                        counter.fetch_add(1, Ordering::Release);
                        wake.wake();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.raw_os_error() == Some(5) => break, // Linux PTY hangup
                    Err(err) => panic!("PTY read failed: {err}"),
                }
            }
            done.store(true, Ordering::Release);
            wake.wake();
        });
        Self {
            spawned,
            eof,
            reads,
            copied,
            term,
            input,
            master: pair.master,
            child,
            size,
        }
    }
    pub fn resize(&mut self, size: Size) {
        if self.size != size && self.master.resize(size.pty()).is_ok() {
            self.term.lock().unwrap().resize(size);
            self.size = size;
        }
    }
    /// The child's exit status once it has exited.
    pub fn exit_status(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok()??;
        Some(match status.signal() {
            Some(signal) => format!("signal {signal}"),
            None => format!("code {}", status.exit_code()),
        })
    }
    /// The visible screen as text, one line per row with trailing blanks removed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn text(&self) -> String {
        let term = self.term.lock().unwrap();
        (0..term.screen_lines())
            .map(|y| {
                let row = &term.grid()[Line(y as i32)];
                (0..term.columns())
                    .map(|x| row[Column(x)].c)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn parse(bytes: &[u8]) -> String {
        let listener = Listener::default();
        let term = Mutex::new(new_term(Size(80, 24), listener.clone()));
        let (reply, _) = advance(&term, &mut Processor::new(), &listener, bytes);
        String::from_utf8(reply).unwrap()
    }

    #[test]
    fn answers_terminal_queries() {
        assert_eq!(parse(b"ab\x1b[6n"), "\x1b[1;3R");
        assert_eq!(parse(b"\x1b[c"), "\x1b[?6c");
        assert!(parse(b"\x1b[>c").starts_with("\x1b[>0;"));
        assert!(parse(b"\x1b]10;?\x07").contains("]10;rgb:e5e5/e5e5/e5e5"));
        assert!(parse(b"\x1b]11;?\x1b\\").contains("]11;rgb:1818/1818/1818"));
        assert_eq!(parse(b"\x1b[?u"), "\x1b[?0u");
        assert_eq!(parse(b"\x1b[>1u\x1b[?u"), "\x1b[?1u");
        assert_eq!(parse(b"\x1b[?2004$p"), "\x1b[?2004;2$y");
        assert_eq!(parse(b"\x1b[18t"), "\x1b[8;24;80t");
    }

    #[test]
    fn reports_kitty_and_paste_modes() {
        use alacritty_terminal::term::TermMode;
        let listener = Listener::default();
        let term = Mutex::new(new_term(Size(80, 24), listener.clone()));
        advance(
            &term,
            &mut Processor::new(),
            &listener,
            b"\x1b[>1u\x1b[?2004h",
        );
        let mode = *term.lock().unwrap().mode();
        assert!(mode.contains(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::BRACKETED_PASTE));
    }

    fn run(line: &str) -> Pane {
        let mut pane = Pane::new(Wake::new().0, Program::Command(line));
        let start = Instant::now();
        while !pane.eof.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", pane.text());
            thread::sleep(Duration::from_millis(10));
        }
        while pane.exit_status().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(10));
        }
        pane
    }

    #[test]
    fn replies_reach_the_program_through_the_pty() {
        let pane = run("stty -echo -icanon min 1; printf '\\033[c'; head -c 5 | od -An -tx1");
        assert!(pane.text().contains("1b 5b 3f 36 63"), "{}", pane.text());
    }

    #[test]
    fn command_runs_under_a_session_leader_shell_with_a_foreground_tty() {
        let pane = run("awk '{print \"STAT\", $1, $4, $5, $6, $7, $8}' /proc/self/stat");
        let text = pane.text();
        let line = text.lines().find(|l| l.starts_with("STAT")).expect(&text);
        let f: Vec<i64> = line
            .split(' ')
            .skip(1)
            .map(|v| v.parse().unwrap())
            .collect();
        let [pid, parent, group, session, tty, foreground] = f[..] else {
            panic!("{line}")
        };
        assert_ne!(session, pid, "command must not lead the session");
        assert_eq!(session, parent, "parent must be the session-leading shell");
        assert_ne!(tty, 0, "controlling terminal");
        assert_eq!(group, foreground, "foreground process group");
        let tty = run(": </dev/tty && echo TTY_OK");
        assert!(tty.text().contains("TTY_OK"), "{}", tty.text());
    }

    /// Runs roomia's own `user_terminal()` check inside the PTY. Build `tty-probe` into the same
    /// target directory first (or set `TTY_PROBE`); run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn roomia_user_terminal_probe() {
        let probe = std::env::var("TTY_PROBE").unwrap_or_else(|_| {
            let exe = std::env::current_exe().unwrap();
            let mut probe = exe.ancestors().map(|dir| dir.join("tty-probe"));
            let probe = probe.find(|p| p.is_file()).expect("built tty-probe");
            probe.to_string_lossy().into_owned()
        });
        let pane = run(&probe);
        println!("{}", pane.text().trim_end());
    }

    /// Key write to parsed echo, without the GUI frame: the floor under keypress-to-glyph.
    #[test]
    fn pty_echo_round_trip() {
        let pane = Pane::new(Wake::new().0, Program::Command("cat"));
        thread::sleep(Duration::from_millis(200));
        let mut samples = Vec::new();
        for i in 0..200 {
            let before = pane.reads.load(Ordering::Acquire);
            let sent = Instant::now();
            pane.input.send(if i % 2 == 0 { b"x" } else { b"\x7f" });
            while pane.reads.load(Ordering::Acquire) == before {
                assert!(sent.elapsed() < Duration::from_secs(2), "no echo");
                thread::yield_now();
            }
            samples.push(sent.elapsed().as_micros());
        }
        samples.sort_unstable();
        println!("PTY_ECHO_P50_US={}", samples[99]);
        println!("PTY_ECHO_P99_US={}", samples[197]);
    }

    #[test]
    fn exit_status_and_ctrl_c() {
        let mut pane = run("exit 3");
        assert_eq!(pane.exit_status().as_deref(), Some("code 3"));
        let mut pane = Pane::new(Wake::new().0, Program::Command("sleep 30"));
        thread::sleep(Duration::from_millis(300));
        pane.input.send(b"\x03");
        let start = Instant::now();
        while pane.exit_status().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "Ctrl+C did not stop sleep"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // The shell survives the SIGINT it shares with its child and reports 128 + SIGINT.
        assert_eq!(pane.exit_status().as_deref(), Some("code 130"));
    }

    #[test]
    fn resize_reaches_the_program() {
        let mut pane = Pane::new(
            Wake::new().0,
            Program::Command("stty -echo -icanon min 1; head -c 1 >/dev/null; stty size"),
        );
        pane.resize(Size(100, 30));
        thread::sleep(Duration::from_millis(200));
        pane.input.send(b"x");
        let start = Instant::now();
        while !pane.text().contains("30 100") {
            assert!(start.elapsed() < Duration::from_secs(5), "{}", pane.text());
            thread::sleep(Duration::from_millis(10));
        }
    }
}
