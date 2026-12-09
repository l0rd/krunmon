//! What the monitor and `krunmon exec` share: non-blocking streams in a poll
//! loop, signals, attached clients, and the pipes that Podman passes as it
//! does to conmon.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use crate::protocol::Output;
use crate::util;

/// How much to read at once. Podman reads messages of up to this size and one
/// byte from the attach socket.
pub const BUF_SIZE: usize = 8192;
/// Stop reading from a side when the other is this far behind.
pub const MAX_BACKLOG: usize = 256 * 1024;
/// Longest message on a control connection.
pub const MAX_LINE: usize = 64 * 1024;
/// How long to wait for attached clients to read the last output.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe, and errno is restored.
    unsafe {
        let errno = libc::__error();
        let saved = *errno;
        libc::write(
            SIGNAL_PIPE.load(Ordering::Relaxed),
            (&raw const byte).cast(),
            1,
        );
        *errno = saved;
    }
}

/// Returns a pipe that has a byte for each of the signals that arrives.
pub fn catch_signals(signals: &[libc::c_int]) -> io::Result<File> {
    let (r, w) = util::pipe()?;
    util::set_nonblocking(r.as_raw_fd())?;
    util::set_nonblocking(w.as_raw_fd())?;
    SIGNAL_PIPE.store(w.into_raw_fd(), Ordering::Relaxed);
    for &signal in signals {
        // SAFETY: the handler only does what is allowed in one.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            util::check(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
        }
    }
    Ok(File::from(r))
}

pub fn listen(name: &str) -> io::Result<UnixListener> {
    match std::fs::remove_file(name) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(name)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Accepts all pending connections.
pub fn accept(listener: &UnixListener) -> Vec<UnixStream> {
    let mut streams = Vec::new();
    while let Ok((stream, _)) = listener.accept() {
        if stream.set_nonblocking(true).is_ok() {
            streams.push(stream);
        }
    }
    streams
}

/// What a read on a non-blocking descriptor gave.
pub enum ReadResult {
    Data(usize),
    Nothing,
    Eof,
}

pub fn read(mut src: impl Read, buf: &mut [u8]) -> ReadResult {
    match src.read(buf) {
        Ok(0) => ReadResult::Eof,
        Ok(n) => ReadResult::Data(n),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
            ReadResult::Nothing
        }
        Err(_) => ReadResult::Eof,
    }
}

/// Data waiting to be written to a non-blocking stream.
#[derive(Default)]
pub struct Queue(VecDeque<u8>);

impl Queue {
    pub fn push(&mut self, data: &[u8]) {
        self.0.extend(data);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Writes as much as possible. Fails if the stream is closed.
    pub fn flush(&mut self, mut dst: impl Write) -> io::Result<()> {
        while !self.0.is_empty() {
            match dst.write(self.0.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => drop(self.0.drain(..n)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// A connection with messages of one line.
pub struct LineConn {
    pub stream: UnixStream,
    pub input: Vec<u8>,
    pub output: Queue,
}

impl LineConn {
    pub fn new(stream: UnixStream) -> Self {
        LineConn {
            stream,
            input: Vec::new(),
            output: Queue::default(),
        }
    }

    /// Reads what is there. Returns whether the connection is still open.
    pub fn fill(&mut self) -> bool {
        let mut buf = [0; BUF_SIZE];
        match read(&self.stream, &mut buf) {
            ReadResult::Data(n) => {
                self.input.extend_from_slice(&buf[..n]);
                // A message must end at some point.
                self.input.len() <= MAX_LINE || self.input.contains(&b'\n')
            }
            ReadResult::Nothing => true,
            ReadResult::Eof => false,
        }
    }

    pub fn next_line(&mut self) -> Option<Vec<u8>> {
        let end = self.input.iter().position(|&b| b == b'\n')?;
        let mut line: Vec<u8> = self.input.drain(..=end).collect();
        line.pop();
        Some(line)
    }

    pub fn send(&mut self, msg: &impl serde::Serialize) {
        if let Ok(mut line) = serde_json::to_vec(msg) {
            line.push(b'\n');
            self.output.push(&line);
        }
    }
}

/// A client of the attach socket.
pub struct AttachClient {
    pub stream: UnixStream,
    pub output: Queue,
    /// The client sends no more.
    pub eof: bool,
}

impl AttachClient {
    pub fn new(stream: UnixStream) -> Self {
        AttachClient {
            stream,
            output: Queue::default(),
            eof: false,
        }
    }

    /// Queues output of the container for the client, in a message as conmon
    /// sends them: its length with the kind, the kind, and the data.
    pub fn push(&mut self, output: Output, data: &[u8]) {
        self.output
            .push(&u32::try_from(data.len() + 1).unwrap_or(0).to_be_bytes());
        self.output.push(&[output as u8]);
        self.output.push(data);
    }

    /// Sends what is left, waiting for the client for a while.
    pub fn flush_last(&mut self) {
        let _ = self.stream.set_nonblocking(false);
        let _ = self.stream.set_write_timeout(Some(FLUSH_TIMEOUT));
        let _ = self.output.flush(&self.stream);
    }
}

/// Returns the pipe that Podman passed in an environment variable.
pub fn env_pipe(name: &str) -> Option<File> {
    let fd: RawFd = std::env::var(name).ok()?.parse().ok()?;
    // SAFETY: Podman passed the descriptor for this.
    let file = unsafe { File::from_raw_fd(fd) };
    util::set_cloexec(fd).ok()?;
    Some(file)
}

/// Writes a message that Podman reads with readConmonPipeData: a PID or an
/// error.
pub fn report(pipe: &mut Option<File>, data: i64, message: &str) {
    if let Some(pipe) = pipe {
        let msg = serde_json::json!({"data": data, "message": message});
        let _ = writeln!(pipe, "{msg}");
    }
}

/// Runs the exit command, after a delay if any, in a session of its own.
pub fn spawn_exit_command(command: &[String], delay: Option<Duration>) -> io::Result<()> {
    let [program, args @ ..] = command else {
        return Ok(());
    };
    let mut command = match delay.filter(|d| !d.is_zero()) {
        // The process that waits must not be the one that Podman waits for.
        Some(delay) => {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(r#"sleep "$0" && exec "$@""#)
                .arg(delay.as_secs().to_string())
                .arg(program)
                .args(args);
            command
        }
        None => {
            let mut command = Command::new(program);
            command.args(args);
            command
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| util::check(libc::setsid()).map(|_| ()));
    }
    command.spawn().map(|_| ())
}
