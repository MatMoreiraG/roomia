use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::Dimensions,
    term::Config,
    vte::ansi::Processor,
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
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
            pixel_width: 0,
            pixel_height: 0,
        }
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
impl EventListener for Input {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            self.send(text.as_bytes());
        }
    }
}

pub struct Pane {
    pub term: Arc<Mutex<Term<Input>>>,
    pub input: Input,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    pub eof: Arc<AtomicBool>,
    pub spawned: std::time::Instant,
    size: Size,
}
impl Pane {
    pub fn new(dirty: Arc<AtomicBool>, file: Option<&str>) -> Self {
        let size = Size(80, 24);
        let pair = native_pty_system().openpty(size.pty()).expect("open PTY");
        let mut command = if let Some(file) = file {
            let mut cat = CommandBuilder::new("cat");
            cat.cwd(std::env::current_dir().expect("benchmark working directory"));
            cat.arg("--");
            cat.arg(file);
            cat
        } else {
            CommandBuilder::new(std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()))
        };
        command.env("TERM", "xterm-256color");
        let spawned = std::time::Instant::now();
        let child = pair.slave.spawn_command(command).expect("spawn shell");
        drop(pair.slave);
        let input = Input(Arc::new(Mutex::new(pair.master.take_writer().unwrap())));
        let term = Arc::new(Mutex::new(Term::new(
            Config::default(),
            &size,
            input.clone(),
        )));
        let state = term.clone();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let eof = Arc::new(AtomicBool::new(false));
        let done = eof.clone();
        thread::spawn(move || {
            let mut parser: Processor = Processor::new();
            let mut buf = [0; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        parser.advance(&mut *state.lock().unwrap(), &buf[..n]);
                        dirty.store(true, Ordering::Release);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.raw_os_error() == Some(5) => break, // Linux PTY hangup
                    Err(err) => panic!("PTY read failed: {err}"),
                }
            }
            done.store(true, Ordering::Release);
            dirty.store(true, Ordering::Release);
        });
        Self {
            spawned,
            eof,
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
}
impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
