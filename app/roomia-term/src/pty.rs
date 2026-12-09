//! A program on a pseudo-terminal, its grid and its I/O threads. No GUI types.
//!
//! Threads and locks:
//!
//! - The **reader thread** reads output in chunks of up to [`READ_CHUNK`] bytes. For each chunk
//!   it takes the grid lock, parses, collects the program's requests, and releases the lock
//!   ([`emulator::advance`]). Replies, clipboard and title notices are handed on after that.
//! - The **writer thread** owns the PTY writer. Keys, pastes and query replies reach it through a
//!   channel, so neither the UI nor the reader ever blocks on a full PTY input buffer, and a write
//!   never happens under the grid lock.
//! - The **UI** takes the grid lock once per frame to copy the rows that changed
//!   ([`crate::grid::snapshot`]), and briefly for selection and scrolling. It is woken through
//!   [`Updates`]: one message per clean-to-dirty change, re-armed by [`Session::rearm`].
//!
//! Resizes reflow the grid at once and reach the PTY after [`RESIZE_DEBOUNCE`], so a window drag
//! sends the program one `SIGWINCH` per pause instead of one per pixel.

use crate::{
    emulator::{self, Answers, Listener, lock},
    grid,
    program::{Program, SpawnOptions},
    settings::TermSettings,
};
use alacritty_terminal::{Term, grid::Dimensions, vte::ansi::Processor};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use portable_pty::{MasterPty, PtySize, native_pty_system};
use std::{
    fmt,
    io::{self, Read, Write},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Largest chunk parsed under one hold of the grid lock.
pub const READ_CHUNK: usize = 8192;
/// How long a size must stay unchanged before the PTY (and so the program) is told.
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(40);

/// A grid size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub columns: u16,
    pub lines: u16,
}

impl GridSize {
    /// At least 2 columns and 1 line, the smallest grid Alacritty handles.
    pub const fn new(columns: u16, lines: u16) -> Self {
        Self {
            columns: if columns < 2 { 2 } else { columns },
            lines: if lines < 1 { 1 } else { lines },
        }
    }

    fn pty(self, answers: &Answers) -> PtySize {
        PtySize {
            cols: self.columns,
            rows: self.lines,
            pixel_width: self.columns.saturating_mul(answers.cell_width),
            pixel_height: self.lines.saturating_mul(answers.cell_height),
        }
    }
}

impl Dimensions for GridSize {
    fn columns(&self) -> usize {
        self.columns.into()
    }
    fn screen_lines(&self) -> usize {
        self.lines.into()
    }
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
}

/// How a session's program ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(u32),
    Signal(String),
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "code {code}"),
            Exit::Signal(signal) => write!(f, "signal {signal}"),
        }
    }
}

/// Wake-ups for the UI: a message after new output was parsed, or at end of file.
pub type Updates = UnboundedReceiver<()>;

#[derive(Clone)]
struct Wake {
    dirty: Arc<AtomicBool>,
    tx: UnboundedSender<()>,
}

impl Wake {
    fn channel() -> (Self, Updates) {
        let (tx, rx) = unbounded();
        let dirty = Arc::default();
        (Self { dirty, tx }, rx)
    }

    fn wake(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.tx.unbounded_send(());
        }
    }
}

/// State the reader thread hands to the owner, outside the grid lock.
#[derive(Default)]
struct Shared {
    eof: AtomicBool,
    reads: AtomicU64,
    bell: AtomicBool,
    clipboard: Mutex<Option<String>>,
    title: Mutex<Option<Option<String>>>,
    error: Mutex<Option<String>>,
}

pub struct Session {
    term: Arc<Mutex<Term<Listener>>>,
    input: mpsc::Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    shared: Arc<Shared>,
    wake: Wake,
    /// What query replies report; shared with the reader thread so a theme change reaches them.
    answers: Arc<Mutex<Answers>>,
    /// The grid's size.
    size: GridSize,
    /// When the PTY should be told about `size`, if it has not been yet.
    resize_due: Option<Instant>,
    exit: Option<Exit>,
}

fn other(err: impl fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

impl Session {
    /// Start `program` on a new PTY. The returned [`Updates`] wake the owner after output; a
    /// headless owner may drop it and poll instead.
    pub fn spawn(program: &Program, options: &SpawnOptions) -> io::Result<(Self, Updates)> {
        let size = options.size;
        let answers = Arc::new(Mutex::new(options.answers.clone()));
        let pair = native_pty_system()
            .openpty(size.pty(&options.answers))
            .map_err(other)?;
        let child = pair
            .slave
            .spawn_command(program.command(options))
            .map_err(other)?;
        drop(pair.slave);
        let writer = pair.master.take_writer().map_err(other)?;
        let reader = pair.master.try_clone_reader().map_err(other)?;

        let listener = Listener::default();
        let term = Arc::new(Mutex::new(emulator::new_term_with(
            size,
            listener.clone(),
            &options.settings,
        )));
        let shared = Arc::new(Shared::default());
        let (wake, updates) = Wake::channel();
        let (input, queue) = mpsc::channel();

        thread::Builder::new()
            .name("roomia-term-writer".into())
            .spawn(move || write_loop(writer, queue))?;
        let reader_state = ReaderState {
            term: term.clone(),
            listener,
            answers: answers.clone(),
            shared: shared.clone(),
            wake: wake.clone(),
            replies: input.clone(),
        };
        thread::Builder::new()
            .name("roomia-term-reader".into())
            .spawn(move || reader_state.run(reader))?;

        let session = Self {
            term,
            input,
            master: pair.master,
            child,
            shared,
            wake,
            answers,
            size,
            resize_due: None,
            exit: None,
        };
        Ok((session, updates))
    }

    /// The grid. Hold the guard briefly: the reader thread waits for it to parse output.
    pub fn lock(&self) -> MutexGuard<'_, Term<Listener>> {
        lock(&self.term)
    }

    /// Queue bytes for the program. Never blocks.
    pub fn send(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.input.send(bytes.to_vec());
        }
    }

    /// Called by the owner before it reads the grid, so later output wakes it again.
    pub fn rearm(&self) {
        self.wake.dirty.store(false, Ordering::Release);
    }

    /// The grid's size, which may be ahead of the PTY's during a debounce.
    pub fn size(&self) -> GridSize {
        self.size
    }

    /// The size the PTY reports, as the program sees it.
    pub fn pty_size(&self) -> io::Result<GridSize> {
        let size = self.master.get_size().map_err(other)?;
        Ok(GridSize::new(size.cols, size.rows))
    }

    /// The process id of the program the session started (the session leader on its PTY).
    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Change how many lines of scrollback the grid keeps.
    pub fn set_history(&mut self, lines: usize) {
        let mut term = self.lock();
        term.set_options(emulator::term_config(&TermSettings {
            scrollback: lines,
            ..TermSettings::default()
        }));
    }

    /// Change what query replies report, for example after a theme change. A new cell size
    /// reaches the PTY's pixel size on the next housekeeping tick.
    pub fn set_answers(&mut self, answers: Answers) {
        let mut current = lock(&self.answers);
        if *current == answers {
            return;
        }
        let cell_changed =
            (current.cell_width, current.cell_height) != (answers.cell_width, answers.cell_height);
        *current = answers;
        drop(current);
        if cell_changed {
            self.resize_due = Some(Instant::now());
        }
    }

    /// Reflow the grid to `size` now and schedule the PTY resize for `now + RESIZE_DEBOUNCE`.
    /// Another request inside the window pushes the deadline back.
    pub fn request_resize(&mut self, size: GridSize, now: Instant) {
        if size != self.size {
            self.lock().resize(size);
            self.size = size;
            self.resize_due = Some(now + RESIZE_DEBOUNCE);
        }
    }

    /// Tell the PTY about a pending resize once its deadline has passed. Returns whether it did.
    pub fn apply_resize(&mut self, now: Instant) -> bool {
        if self.resize_due.is_none_or(|due| now < due) {
            return false;
        }
        self.resize_due = None;
        let size = self.size.pty(&lock(&self.answers));
        self.master.resize(size).is_ok()
    }

    /// Resize the grid and the PTY at once.
    pub fn resize_now(&mut self, size: GridSize) {
        let now = Instant::now();
        self.request_resize(size, now);
        self.apply_resize(now + RESIZE_DEBOUNCE);
    }

    /// Whether the PTY reached end of file (every process holding it has exited).
    pub fn is_eof(&self) -> bool {
        self.shared.eof.load(Ordering::Acquire)
    }

    /// Count of output chunks parsed so far.
    pub fn reads(&self) -> u64 {
        self.shared.reads.load(Ordering::Acquire)
    }

    /// Text the program copied with OSC 52 since the last call.
    pub fn take_clipboard(&self) -> Option<String> {
        lock(&self.shared.clipboard).take()
    }

    /// The latest title change since the last call; `Some(None)` when the program reset it.
    pub fn take_title(&self) -> Option<Option<String>> {
        lock(&self.shared.title).take()
    }

    /// Whether the program rang the bell since the last call.
    pub fn take_bell(&self) -> bool {
        self.shared.bell.swap(false, Ordering::AcqRel)
    }

    /// A read error other than the hangup that ends every session, if one stopped the reader.
    pub fn read_error(&self) -> Option<String> {
        lock(&self.shared.error).clone()
    }

    /// The program's exit status once it has exited.
    pub fn exit_status(&mut self) -> Option<Exit> {
        if self.exit.is_none() {
            let status = self.child.try_wait().ok()??;
            self.exit = Some(match status.signal() {
                Some(signal) => Exit::Signal(signal.to_string()),
                None => Exit::Code(status.exit_code()),
            });
        }
        self.exit.clone()
    }

    /// The visible screen as text, one line per row with trailing blanks removed.
    pub fn screen_text(&self) -> String {
        grid::screen_text(&self.lock())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.exit_status().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn write_loop(mut writer: Box<dyn Write + Send>, queue: mpsc::Receiver<Vec<u8>>) {
    // Ends when every sender (the session and the reader) is gone, or the PTY is closed.
    while let Ok(bytes) = queue.recv() {
        if writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
    }
}

struct ReaderState {
    term: Arc<Mutex<Term<Listener>>>,
    listener: Listener,
    answers: Arc<Mutex<Answers>>,
    shared: Arc<Shared>,
    wake: Wake,
    replies: mpsc::Sender<Vec<u8>>,
}

impl ReaderState {
    fn run(self, mut reader: Box<dyn Read + Send>) {
        let mut parser: Processor = Processor::new();
        let mut buf = vec![0; READ_CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Copied out so the UI never waits on a parse to change the answers.
                    let answers = lock(&self.answers).clone();
                    self.parsed(emulator::advance(
                        &self.term,
                        &mut parser,
                        &self.listener,
                        &answers,
                        &buf[..n],
                    ))
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                // EIO is how Linux reports that the last slave side closed.
                Err(err) if err.raw_os_error() == Some(5) => break,
                Err(err) => {
                    *lock(&self.shared.error) = Some(err.to_string());
                    break;
                }
            }
        }
        self.shared.eof.store(true, Ordering::Release);
        self.wake.wake();
    }

    fn parsed(&self, out: emulator::Output) {
        if !out.reply.is_empty() {
            let _ = self.replies.send(out.reply);
        }
        if out.clipboard.is_some() {
            *lock(&self.shared.clipboard) = out.clipboard;
        }
        if out.title.is_some() {
            *lock(&self.shared.title) = out.title;
        }
        if out.bell {
            self.shared.bell.store(true, Ordering::Release);
        }
        self.shared.reads.fetch_add(1, Ordering::Release);
        self.wake.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_size_has_a_floor() {
        assert_eq!(GridSize::new(0, 0), GridSize::new(2, 1));
        assert_eq!(Exit::Code(3).to_string(), "code 3");
    }
}
