//! `krunmon exec` runs a command in a running container for an exec session of
//! Podman. It is what `conmon --exec` is on Linux, and follows its protocol
//! with Podman: the sync, start and attach pipes, the attach socket and the
//! control FIFO in the bundle directory of the session, and the exit file.
//!
//! The command runs in the guest. The monitor of the container asks the guest
//! to run it, and passes the streams that the guest opens for the session on
//! to this process, which then stands for the command on the host: Podman
//! signals it and waits for it as it would for the command on Linux. Signals
//! go on to the command, and the guest kills the command if this process goes
//! away.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use crate::cli::{self, ExecConfig};
use crate::fdpass;
use crate::fifo::CtlFifo;
use crate::io::{
    AttachClient, BUF_SIZE, LineConn, MAX_BACKLOG, MAX_LINE, Queue, ReadResult, accept,
    catch_signals, env_pipe, listen, read, report, spawn_exit_command,
};
use crate::protocol::{
    ATTACH_SOCKET, CTL_FIFO, CTL_SOCKET, Credit, EXEC_CONTROL, EXEC_STDERR, EXEC_STDIN,
    EXEC_STDOUT, ExecReply, GuestEvent, OUTPUT_WINDOW, Output, SessionRequest,
};
use crate::util;

/// How long the guest may take to open the streams of the session and to run
/// the command.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// The container stopped while the command ran, which killed it.
const EXIT_CODE_KILLED: i32 = 128 + libc::SIGKILL;

/// Signals that go on to the command.
const SIGNALS: [libc::c_int; 6] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

/// The pipes that Podman passes, as to conmon.
struct Pipes {
    /// Gets the PID that stands for the command, or an error.
    sync: Option<File>,
    /// Has a byte when the process may go on, twice: once it is set up,
    /// and once Podman is attached.
    start: Option<File>,
    /// Gets a message once the attach socket is there.
    attach: Option<File>,
}

/// Returns the exit code of the process that Podman waits for. The session
/// itself goes on in the background.
pub fn run(args: &[String]) -> i32 {
    let cfg = match cli::parse_exec(args.to_vec()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("krunmon exec: {e}");
            return 2;
        }
    };
    let mut pipes = Pipes {
        sync: env_pipe("_OCI_SYNCPIPE"),
        start: env_pipe("_OCI_STARTPIPE"),
        attach: env_pipe("_OCI_ATTACHPIPE"),
    };
    // SAFETY: there is only one thread, so the child may do anything.
    match unsafe { libc::fork() } {
        -1 => {
            eprintln!("krunmon exec: fork: {}", io::Error::last_os_error());
            return 1;
        }
        0 => {}
        _ => return 0,
    }
    match Session::start(cfg, &mut pipes) {
        Ok(mut session) => {
            report(&mut pipes.sync, i64::from(std::process::id()), "");
            drop(pipes);
            session.run()
        }
        Err(e) => {
            let msg = e.to_string();
            report(&mut pipes.attach, -1, &msg);
            report(&mut pipes.sync, -1, &msg);
            1
        }
    }
}

fn daemonize(cfg: &ExecConfig) -> io::Result<()> {
    // SAFETY: plain system calls.
    unsafe {
        util::check(libc::setsid())?;
        libc::umask(0o077);
    }
    let null = File::options().read(true).write(true).open("/dev/null")?;
    for fd in 0..3 {
        // SAFETY: replaces the standard streams, which nothing holds.
        unsafe { util::check(libc::dup2(null.as_raw_fd(), fd))? };
    }
    // Paths of sockets are short, so the ones here are relative.
    std::env::set_current_dir(&cfg.bundle)
}

/// Waits for Podman to say that the process may go on.
fn wait_start(pipe: &mut Option<File>) -> io::Result<()> {
    let Some(pipe) = pipe else {
        return Ok(()); // not run by Podman
    };
    let mut byte = [0];
    match pipe.read(&mut byte) {
        Ok(1) => Ok(()),
        Ok(_) => Err(io::Error::other("podman gave up on the exec session")),
        Err(e) => Err(e),
    }
}

/// Asks the monitor of the container to run the command, and returns the
/// streams of the session by kind.
fn request_exec(
    cfg: &ExecConfig,
    config: serde_json::Value,
) -> io::Result<Vec<(String, UnixStream)>> {
    // Socket paths are limited to about 100 bytes: connect from the run
    // directory.
    std::env::set_current_dir(&cfg.run_dir)?;
    let stream = UnixStream::connect(CTL_SOCKET);
    std::env::set_current_dir(&cfg.bundle)?;
    let stream = stream.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("connecting to the monitor of the container: {e}"),
        )
    })?;
    let request = serde_json::json!({
        "op": "exec",
        "session": cfg.session,
        "terminal": cfg.terminal,
        "stdin": cfg.stdin,
        "config": config,
    });
    let mut line = serde_json::to_vec(&request).map_err(io::Error::other)?;
    line.push(b'\n');
    (&stream).write_all(&line)?;

    stream.set_read_timeout(Some(START_TIMEOUT))?;
    let mut input = Vec::new();
    let mut fds = Vec::new();
    let end = loop {
        if let Some(end) = input.iter().position(|&b| b == b'\n') {
            break end;
        }
        let mut buf = [0; 4096];
        let n = match fdpass::recv(&stream, &mut buf, &mut fds) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::other("timed out waiting for the guest"));
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(io::Error::other("the monitor of the container went away"));
        }
        input.extend_from_slice(&buf[..n]);
        if input.len() > MAX_LINE {
            return Err(io::Error::other("invalid reply from the monitor"));
        }
    };
    let reply: ExecReply = serde_json::from_slice(&input[..end]).map_err(io::Error::other)?;
    if !reply.error.is_empty() {
        return Err(io::Error::other(reply.error));
    }
    if reply.streams.len() != fds.len() {
        return Err(io::Error::other("the monitor passed the wrong streams"));
    }
    Ok(reply
        .streams
        .into_iter()
        .zip(fds.into_iter().map(UnixStream::from))
        .collect())
}

/// Waits for the guest to run the command. Returns what the guest sent after
/// saying so.
fn wait_started(control: &mut UnixStream) -> io::Result<Vec<u8>> {
    control.set_read_timeout(Some(START_TIMEOUT))?;
    let mut input = Vec::new();
    loop {
        if let Some(end) = input.iter().position(|&b| b == b'\n') {
            let event: GuestEvent =
                serde_json::from_slice(&input[..end]).map_err(io::Error::other)?;
            input.drain(..=end);
            return match event {
                GuestEvent::Started => Ok(input),
                GuestEvent::Failed { error } => Err(io::Error::other(error)),
                _ => Err(io::Error::other("unexpected event from the guest")),
            };
        }
        let mut buf = [0; 1024];
        let n = match control.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::other("timed out waiting for the guest"));
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(io::Error::other(
                "the guest ended the session before running the command",
            ));
        }
        input.extend_from_slice(&buf[..n]);
        if input.len() > MAX_LINE {
            return Err(io::Error::other("invalid event from the guest"));
        }
    }
}

/// An entry of the poll set.
#[derive(Clone, Copy)]
enum Token {
    Signals,
    Attach,
    Fifo,
    Control,
    Stdin,
    Output(Output),
    AttachClient(usize),
}

struct Session {
    cfg: ExecConfig,
    signals: File,
    attach: UnixListener,
    attach_clients: Vec<AttachClient>,
    fifo: CtlFifo,
    control: Option<LineConn>,
    stdin: Option<UnixStream>,
    stdin_queue: Queue,
    stdin_eof: bool,
    stdout: Option<UnixStream>,
    stderr: Option<UnixStream>,
    /// The exit code of the command, once it exited.
    code: Option<i32>,
    /// The credit for the output that the guest is owed.
    credit: Credit,
}

impl Session {
    /// Sets up the session as Podman expects, and runs the command.
    fn start(cfg: ExecConfig, pipes: &mut Pipes) -> io::Result<Self> {
        daemonize(&cfg)?;
        wait_start(&mut pipes.start)?;
        let signals = catch_signals(&SIGNALS)?;
        let attach = listen(ATTACH_SOCKET)?;
        let mut fifo = CtlFifo::create(CTL_FIFO.as_ref())?;
        report(&mut pipes.attach, 0, "");
        pipes.attach = None;
        wait_start(&mut pipes.start)?;

        let config = std::fs::read(&cfg.config)?;
        let mut config: serde_json::Value =
            serde_json::from_slice(&config).map_err(io::Error::other)?;
        // Podman sets the size before it starts the command, so that the
        // command gets it from the start.
        if cfg.terminal
            && let Some((height, width)) = fifo.read_size()
            && let Some(process) = config.get_mut("process").and_then(|p| p.as_object_mut())
        {
            process.insert(
                "consoleSize".into(),
                serde_json::json!({"height": height, "width": width}),
            );
        }

        let mut session = Session {
            signals,
            attach,
            attach_clients: Vec::new(),
            fifo,
            control: None,
            stdin: None,
            stdin_queue: Queue::default(),
            stdin_eof: !cfg.stdin,
            stdout: None,
            stderr: None,
            code: None,
            credit: Credit::default(),
            cfg,
        };
        for (kind, stream) in request_exec(&session.cfg, config)? {
            match kind.as_str() {
                EXEC_CONTROL => session.control = Some(LineConn::new(stream)),
                EXEC_STDIN => session.stdin = Some(stream),
                EXEC_STDOUT => session.stdout = Some(stream),
                EXEC_STDERR => session.stderr = Some(stream),
                _ => {}
            }
        }
        let Some(control) = &mut session.control else {
            return Err(io::Error::other("the guest opened no control stream"));
        };
        control.stream.set_nonblocking(false)?;
        control.input = wait_started(&mut control.stream)?;
        let streams = [
            session.control.as_ref().map(|c| &c.stream),
            session.stdin.as_ref(),
            session.stdout.as_ref(),
            session.stderr.as_ref(),
        ];
        for stream in streams.into_iter().flatten() {
            stream.set_nonblocking(true)?;
        }
        Ok(session)
    }

    fn run(&mut self) -> i32 {
        self.on_control_lines();
        // The guest sends no output before this, so that nothing waits
        // for this process to read a stream: see Credit.
        for (output, open) in [
            (Output::Stdout, self.stdout.is_some()),
            (Output::Stderr, self.stderr.is_some()),
        ] {
            if open {
                self.send(&SessionRequest::Credit {
                    stream: output.name().into(),
                    bytes: OUTPUT_WINDOW,
                });
            }
        }
        while !self.finished() {
            if self.poll().is_err() {
                break;
            }
        }
        match self.finish() {
            Ok(()) => 0,
            Err(_) => 1,
        }
    }

    /// Whether the command exited and all its output was read, or the guest
    /// went away.
    fn finished(&self) -> bool {
        self.stdout.is_none()
            && self.stderr.is_none()
            && (self.code.is_some() || self.control.is_none())
    }

    fn poll(&mut self) -> io::Result<()> {
        let mut fds = Vec::new();
        let mut tokens = Vec::new();
        let mut add = |fd, token, r: bool, w: bool| {
            let events = if r { libc::POLLIN } else { 0 } | if w { libc::POLLOUT } else { 0 };
            if events != 0 {
                fds.push(libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
                tokens.push(token);
            }
        };
        add(self.signals.as_raw_fd(), Token::Signals, true, false);
        add(self.attach.as_raw_fd(), Token::Attach, true, false);
        add(self.fifo.fd(), Token::Fifo, true, false);
        if let Some(control) = &self.control {
            let w = !control.output.is_empty();
            add(control.stream.as_raw_fd(), Token::Control, true, w);
        }
        if let Some(stdin) = &self.stdin {
            // It is readable when the guest closes it.
            let w = !self.stdin_queue.is_empty();
            add(stdin.as_raw_fd(), Token::Stdin, true, w);
        }
        // Always read the output: see Credit.
        for (stream, output) in [
            (&self.stdout, Output::Stdout),
            (&self.stderr, Output::Stderr),
        ] {
            if let Some(stream) = stream {
                add(stream.as_raw_fd(), Token::Output(output), true, false);
            }
        }
        for (i, client) in self.attach_clients.iter().enumerate() {
            let r = !client.eof && self.stdin_queue.len() < MAX_BACKLOG;
            let w = !client.output.is_empty();
            add(client.stream.as_raw_fd(), Token::AttachClient(i), r, w);
        }

        // SAFETY: fds is valid for its length.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(e)
            };
        }

        let mut closed_clients = Vec::new();
        for (fd, token) in fds.iter().zip(tokens) {
            if fd.revents == 0 {
                continue;
            }
            match token {
                Token::Signals => self.on_signals(),
                Token::Attach => {
                    for stream in accept(&self.attach) {
                        self.attach_clients.push(AttachClient::new(stream));
                    }
                }
                Token::Fifo => {
                    if let Some((height, width)) = self.fifo.read_size()
                        && self.cfg.terminal
                    {
                        self.send(&SessionRequest::Resize { height, width });
                    }
                }
                Token::Control => self.on_control(),
                Token::Stdin => self.on_stdin(),
                Token::Output(output) => self.on_output(output),
                Token::AttachClient(i) => {
                    if !self.on_attach_client(i, fd.revents) {
                        closed_clients.push(i);
                    }
                }
            }
        }
        for i in closed_clients.into_iter().rev() {
            self.attach_clients.remove(i);
        }
        self.grant_credit();
        Ok(())
    }

    /// Grants the guest credit for the output that left, unless attached
    /// clients fall behind.
    fn grant_credit(&mut self) {
        let behind = self
            .attach_clients
            .iter()
            .any(|c| c.output.len() > MAX_BACKLOG);
        for (output, bytes) in self.credit.grant(behind) {
            self.send(&SessionRequest::Credit {
                stream: output.name().into(),
                bytes,
            });
        }
    }

    fn send(&mut self, request: &SessionRequest) {
        if let Some(control) = &mut self.control {
            control.send(request);
            let _ = control.output.flush(&control.stream);
        }
    }

    fn on_signals(&mut self) {
        let mut buf = [0; 64];
        let ReadResult::Data(n) = read(&self.signals, &mut buf) else {
            return;
        };
        for &signal in &buf[..n] {
            self.send(&SessionRequest::Kill {
                signal: i32::from(signal),
            });
        }
    }

    fn on_control(&mut self) {
        let Some(control) = &mut self.control else {
            return;
        };
        let open = control.output.flush(&control.stream).is_ok() && control.fill();
        self.on_control_lines();
        if !open {
            self.control = None;
            self.stdin = None;
        }
    }

    fn on_control_lines(&mut self) {
        while let Some(line) = self.control.as_mut().and_then(LineConn::next_line) {
            if let Ok(GuestEvent::Exited { code, .. }) = serde_json::from_slice(&line) {
                self.code = Some(code);
            }
        }
    }

    fn on_stdin(&mut self) {
        let Some(stdin) = &self.stdin else { return };
        let closed = matches!(read(stdin, &mut [0; 16]), ReadResult::Eof);
        if closed || self.stdin_queue.flush(stdin).is_err() {
            self.stdin = None;
            self.stdin_eof = true;
            self.stdin_queue = Queue::default();
        }
        self.check_stdin_eof();
    }

    /// Closes standard input when all of it was sent.
    fn check_stdin_eof(&mut self) {
        if self.stdin_eof && self.stdin_queue.is_empty() {
            self.stdin = None;
        }
    }

    fn on_output(&mut self, output: Output) {
        let stream = match output {
            Output::Stdout => &self.stdout,
            Output::Stderr => &self.stderr,
        };
        let Some(stream) = stream else { return };
        let mut buf = [0; BUF_SIZE];
        match read(stream, &mut buf) {
            ReadResult::Data(n) => {
                for client in &mut self.attach_clients {
                    client.push(output, &buf[..n]);
                }
                self.credit.took(output, n);
            }
            ReadResult::Nothing => {}
            ReadResult::Eof => match output {
                Output::Stdout => self.stdout = None,
                Output::Stderr => self.stderr = None,
            },
        }
    }

    /// Returns whether the client is still connected.
    fn on_attach_client(&mut self, i: usize, revents: libc::c_short) -> bool {
        let client = &mut self.attach_clients[i];
        if client.output.flush(&client.stream).is_err() {
            return false;
        }
        if client.eof {
            return revents & libc::POLLHUP == 0;
        }
        if revents & (libc::POLLIN | libc::POLLHUP) == 0 {
            return true;
        }
        let mut buf = [0; BUF_SIZE];
        match read(&client.stream, &mut buf) {
            ReadResult::Data(n) => {
                if !self.stdin_eof {
                    self.stdin_queue.push(&buf[..n]);
                }
            }
            ReadResult::Nothing => {}
            ReadResult::Eof => {
                // The client may still read the output.
                client.eof = true;
                // As with Docker, a terminal stays open.
                if !self.cfg.terminal {
                    self.stdin_eof = true;
                    self.check_stdin_eof();
                }
            }
        }
        true
    }

    fn finish(&mut self) -> io::Result<()> {
        let code = self.code.unwrap_or(EXIT_CODE_KILLED);
        let _ = std::fs::remove_file(ATTACH_SOCKET);
        // Before the clients see the end, so that Podman finds it then.
        let written = util::write_atomic(&self.cfg.exit_dir.join(&self.cfg.id), &code.to_string());
        for client in &mut self.attach_clients {
            client.flush_last();
        }
        self.attach_clients.clear();
        spawn_exit_command(&self.cfg.exit_command, self.cfg.exit_delay)?;
        written
    }
}
