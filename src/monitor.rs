//! The monitor: it talks to Podman, to attached clients, to the guest and to
//! the VMM in a single poll loop.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::{Duration, Instant};

use crate::cli::{Config, LogDriver};
use crate::fdpass;
use crate::fifo::CtlFifo;
use crate::io::{
    AttachClient, BUF_SIZE, LineConn, MAX_BACKLOG, Queue, ReadResult, accept, catch_signals,
    env_pipe, listen, read, report, spawn_exit_command,
};
use crate::log::K8sLog;
use crate::protocol::{
    ATTACH_SOCKET, CTL_FIFO, CTL_SOCKET, Credit, CtlReply, CtlRequest, EXEC_CONTROL, EXEC_STDERR,
    EXEC_STDIN, EXEC_STDOUT, ExecReply, FIRST_NETWORK_FD, GuestEvent, GuestRequest, Output,
    VSOCK_SOCKET, VmConfig,
};
use crate::util;

/// Most guest connections that have not said yet what they are.
const MAX_NEW_STREAMS: usize = 64;
/// Longest name of a guest stream.
const MAX_STREAM_NAME: usize = 128;
/// How much of the guest console to keep on disk, and in memory for errors.
const MAX_CONSOLE_FILE: usize = 1024 * 1024;
const MAX_CONSOLE_TAIL: usize = 2048;
/// How long the guest may take to run the container.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the guest may take to power off once the container has exited.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(5);
/// Most exec sessions that wait for their streams at once.
const MAX_PENDING_EXECS: usize = 64;

const EXIT_CODE_TIMEOUT: i32 = -1;
const EXIT_CODE_KILLED: i32 = 128 + libc::SIGKILL;
/// The VM ended, and the guest did not say why.
const EXIT_CODE_UNKNOWN: i32 = 255;

/// Runs the monitor and returns the exit code of the process that Podman waits
/// for. The monitor itself goes on in the background.
pub fn run(cfg: Config) -> i32 {
    let mut sync = env_pipe("_OCI_SYNCPIPE");
    // SAFETY: there is only one thread, so the child may do anything.
    match unsafe { libc::fork() } {
        -1 => {
            eprintln!("krunmon: fork: {}", io::Error::last_os_error());
            return 1;
        }
        0 => {}
        _ => return 0,
    }

    let monitor = daemonize(&cfg).and_then(|()| Monitor::new(cfg));
    match monitor {
        Ok(mut monitor) => {
            report(&mut sync, i64::from(std::process::id()), "");
            drop(sync);
            match monitor.run() {
                Ok(()) => 0,
                Err(e) => {
                    monitor.console_log(format!("krunmon: {e}\n").as_bytes());
                    1
                }
            }
        }
        Err(e) => {
            report(&mut sync, -1, &format!("krunmon: {e}"));
            1
        }
    }
}

fn daemonize(cfg: &Config) -> io::Result<()> {
    // SAFETY: plain system calls.
    unsafe {
        util::check(libc::setsid())?;
        libc::umask(0o077);
    }
    if cfg.log != LogDriver::Passthrough {
        let null = File::options().read(true).write(true).open("/dev/null")?;
        for fd in 0..3 {
            // SAFETY: replaces the standard streams, which nothing holds.
            unsafe { util::check(libc::dup2(null.as_raw_fd(), fd))? };
        }
    }
    // Paths of sockets are short, so the ones here are relative.
    std::env::set_current_dir(&cfg.run_dir)
}

/// A guest stream that has not said yet what it is.
struct NewStream {
    stream: UnixStream,
    name: Vec<u8>,
}

/// An exec session whose streams the guest is opening.
struct PendingExec {
    /// The `krunmon exec` that waits for them, a ctl client.
    client: u64,
    /// The kinds of streams to pass on, in this order.
    kinds: Vec<&'static str>,
    streams: HashMap<&'static str, UnixStream>,
    /// What the guest answered, once it did.
    reply: Option<String>,
}

enum State {
    /// Waiting for Podman to start the container.
    Created,
    /// Waiting for the guest; the value is the client to answer.
    Starting(u64),
    Running,
    /// The container could not be started, so it has no exit code.
    Failed,
    Exited {
        code: i32,
        oom: bool,
    },
}

enum Log {
    None,
    Passthrough,
    K8s(K8sLog),
}

struct Vmm {
    child: Child,
    console: Option<ChildStderr>,
    /// The VMM ends when this is closed.
    _lifeline: OwnedFd,
    exited: bool,
}

/// Streams passed to a `krunmon exec`, which stay open here until it has
/// them. macOS may flush a socket whose descriptor is in flight while
/// nothing else refers to it: its collector of descriptors that nothing can
/// receive runs whenever a Unix socket closes, and it can see one that is
/// being received as such. A flushed socket reads as closed, and the guest
/// fails to send to it.
struct HandOff {
    /// The connection that the streams went on, which `krunmon exec` closes
    /// once it has them.
    client: UnixStream,
    _streams: Vec<UnixStream>,
}

/// An entry of the poll set.
#[derive(Clone, Copy)]
enum Token {
    Signals,
    Attach,
    Vsock,
    Ctl,
    Fifo,
    Console,
    Control,
    Stdin,
    Output(Output),
    NewStream(usize),
    AttachClient(usize),
    CtlClient(u64),
    HandOff(usize),
}

struct Monitor {
    cfg: Config,
    state: State,
    log: Log,
    signals: File,
    ctl: UnixListener,
    ctl_clients: HashMap<u64, LineConn>,
    next_client: u64,

    attach: UnixListener,
    attach_clients: Vec<AttachClient>,
    /// Where Podman asks to resize the terminal.
    fifo: Option<CtlFifo>,
    /// The last size asked for the terminal, which the guest gets when it is
    /// there.
    size: Option<(u16, u16)>,

    vsock: UnixListener,
    /// Streams of the guest that have not said yet which one they are.
    new_streams: Vec<NewStream>,
    control: Option<LineConn>,
    stdin: Option<UnixStream>,
    stdin_queue: Queue,
    stdin_eof: bool,
    stdout: Option<UnixStream>,
    stderr: Option<UnixStream>,
    /// The guest closed these.
    stdout_eof: bool,
    stderr_eof: bool,
    /// The credit for the output of the container that the guest is owed.
    credit: Credit,

    vmm: Option<Vmm>,
    /// Locks on disks that only one VM at a time may use.
    disk_locks: Vec<File>,
    /// Connections to the switches of the networks, which keep the VM on
    /// them.
    network_conns: Vec<UnixStream>,
    /// Ctl clients that wait for the guest to answer a request.
    pending: HashMap<u64, u64>,
    /// Exec sessions by ID, and the IDs of the guest requests for them.
    execs: HashMap<String, PendingExec>,
    exec_requests: HashMap<u64, String>,
    handoffs: Vec<HandOff>,
    next_request: u64,
    power_off_sent: bool,
    /// When to end the VM.
    kill_vm_at: Option<Instant>,
    /// When the container has run for too long.
    timeout_at: Option<Instant>,
    timed_out: bool,
    vm_killed: bool,

    console_file: Option<File>,
    console_size: usize,
    console_tail: VecDeque<u8>,
}

impl Monitor {
    fn new(cfg: Config) -> io::Result<Self> {
        let log = match &cfg.log {
            LogDriver::None => Log::None,
            LogDriver::Passthrough => Log::Passthrough,
            LogDriver::K8sFile(path) => Log::K8s(K8sLog::open(
                path,
                cfg.log_size_max,
                cfg.log_max_files,
                cfg.log_tag.clone(),
            )?),
        };
        let signals = catch_signals(&[
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGQUIT,
        ])?;
        let fifo = match &cfg.bundle {
            Some(bundle) => Some(CtlFifo::create(&bundle.join(CTL_FIFO))?),
            None => None,
        };
        let monitor = Monitor {
            state: State::Created,
            log,
            signals,
            ctl: listen(CTL_SOCKET)?,
            ctl_clients: HashMap::new(),
            next_client: 0,
            attach: listen(ATTACH_SOCKET)?,
            attach_clients: Vec::new(),
            fifo,
            size: None,
            vsock: listen(VSOCK_SOCKET)?,
            new_streams: Vec::new(),
            control: None,
            stdin: None,
            stdin_queue: Queue::default(),
            stdin_eof: !cfg.stdin,
            stdout: None,
            stderr: None,
            stdout_eof: false,
            // A terminal is all on standard output.
            stderr_eof: cfg.terminal,
            credit: Credit::default(),
            vmm: None,
            disk_locks: Vec::new(),
            network_conns: Vec::new(),
            pending: HashMap::new(),
            execs: HashMap::new(),
            handoffs: Vec::new(),
            exec_requests: HashMap::new(),
            next_request: 1,
            power_off_sent: false,
            kill_vm_at: None,
            timeout_at: None,
            timed_out: false,
            vm_killed: false,
            console_file: util::new_file("console.log".as_ref()).ok(),
            console_size: 0,
            console_tail: VecDeque::new(),
            cfg,
        };
        if let Some(pidfile) = &monitor.cfg.pidfile {
            util::write_atomic(pidfile, &std::process::id().to_string())?;
        }
        Ok(monitor)
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            self.poll()?;
            self.check_deadlines();
            self.check_power_off();
            if self.finished() {
                return self.finish();
            }
        }
    }

    /// Whether the VM is gone and everything that it sent was read.
    fn finished(&self) -> bool {
        match &self.vmm {
            None => matches!(self.state, State::Failed),
            Some(vmm) => {
                vmm.exited
                    && vmm.console.is_none()
                    && self.control.is_none()
                    && self.stdout.is_none()
                    && self.stderr.is_none()
                    && self.new_streams.is_empty()
            }
        }
    }

    fn poll(&mut self) -> io::Result<()> {
        let mut fds = Vec::new();
        let mut tokens = Vec::new();
        let mut add = |fd: RawFd, token, r: bool, w: bool| {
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

        // Attached clients come before requests to start the container, so
        // that a client that connects first does not miss any output.
        add(self.signals.as_raw_fd(), Token::Signals, true, false);
        add(self.attach.as_raw_fd(), Token::Attach, true, false);
        add(self.vsock.as_raw_fd(), Token::Vsock, true, false);
        add(self.ctl.as_raw_fd(), Token::Ctl, true, false);
        if let Some(fifo) = &self.fifo {
            add(fifo.fd(), Token::Fifo, true, false);
        }
        if let Some(console) = self.vmm.as_ref().and_then(|vmm| vmm.console.as_ref()) {
            add(console.as_raw_fd(), Token::Console, true, false);
        }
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
        for (i, new) in self.new_streams.iter().enumerate() {
            add(new.stream.as_raw_fd(), Token::NewStream(i), true, false);
        }
        for (i, client) in self.attach_clients.iter().enumerate() {
            let r = !client.eof && self.stdin_queue.len() < MAX_BACKLOG;
            let w = !client.output.is_empty();
            add(client.stream.as_raw_fd(), Token::AttachClient(i), r, w);
        }
        for (&id, client) in &self.ctl_clients {
            let w = !client.output.is_empty();
            add(client.stream.as_raw_fd(), Token::CtlClient(id), true, w);
        }
        for (i, handoff) in self.handoffs.iter().enumerate() {
            add(handoff.client.as_raw_fd(), Token::HandOff(i), true, false);
        }

        let timeout = [self.kill_vm_at, self.timeout_at]
            .into_iter()
            .flatten()
            .min()
            .map_or(-1, |t| {
                let left = t.saturating_duration_since(Instant::now());
                i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX)
            });
        // SAFETY: fds is valid for its length.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(e)
            };
        }

        let mut closed_clients = Vec::new();
        let mut closed_streams = Vec::new();
        let mut handed_off = Vec::new();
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
                Token::Vsock => {
                    for stream in accept(&self.vsock) {
                        if self.new_streams.len() < MAX_NEW_STREAMS {
                            self.new_streams.push(NewStream {
                                stream,
                                name: Vec::new(),
                            });
                        }
                    }
                }
                Token::Ctl => {
                    for stream in accept(&self.ctl) {
                        self.ctl_clients
                            .insert(self.next_client, LineConn::new(stream));
                        self.next_client += 1;
                    }
                }
                Token::Fifo => {
                    if let Some(size) = self.fifo.as_mut().and_then(CtlFifo::read_size) {
                        self.size = Some(size);
                        self.send_size();
                    }
                }
                Token::Console => self.on_console(),
                Token::Control => self.on_control(),
                Token::Stdin => self.on_stdin(),
                Token::Output(output) => self.on_output(output),
                Token::NewStream(i) => {
                    if self.on_new_stream(i) {
                        closed_streams.push(i);
                    }
                }
                Token::AttachClient(i) => {
                    if !self.on_attach_client(i, fd.revents) {
                        closed_clients.push(i);
                    }
                }
                Token::CtlClient(id) => self.on_ctl_client(id),
                Token::HandOff(i) => {
                    let mut buf = [0; 64];
                    if let ReadResult::Eof = read(&self.handoffs[i].client, &mut buf) {
                        handed_off.push(i);
                    }
                }
            }
        }
        for i in closed_streams.into_iter().rev() {
            let new = self.new_streams.remove(i);
            self.identify(new);
        }
        for i in closed_clients.into_iter().rev() {
            self.attach_clients.remove(i);
        }
        for i in handed_off.into_iter().rev() {
            self.handoffs.remove(i);
        }
        self.grant_credit();
        Ok(())
    }

    fn on_signals(&mut self) {
        let mut buf = [0; 64];
        let ReadResult::Data(n) = read(&self.signals, &mut buf) else {
            return;
        };
        for &signal in &buf[..n] {
            if i32::from(signal) == libc::SIGCHLD {
                if let Some(vmm) = &mut self.vmm
                    && !vmm.exited
                    && !matches!(vmm.child.try_wait(), Ok(None))
                {
                    vmm.exited = true;
                    self.on_vmm_exit();
                }
                continue;
            }
            // Pass on the request to end, and insist the second time.
            match self.state {
                State::Running if self.kill_vm_at.is_none() => {
                    self.kill_vm_at = Some(Instant::now() + Duration::from_secs(10));
                    self.send_kill(libc::SIGTERM, false, None);
                }
                State::Created => self.state = State::Failed,
                _ => self.kill_vm(),
            }
        }
    }

    fn on_vmm_exit(&mut self) {
        self.kill_vm_at = None;
        self.stdin = None;
    }

    fn on_console(&mut self) {
        let Some(vmm) = &mut self.vmm else { return };
        let Some(console) = &mut vmm.console else {
            return;
        };
        let mut buf = [0; BUF_SIZE];
        match read(console, &mut buf) {
            ReadResult::Data(n) => self.console_log(&buf[..n]),
            ReadResult::Nothing => {}
            ReadResult::Eof => vmm.console = None,
        }
    }

    fn console_log(&mut self, data: &[u8]) {
        self.console_tail.extend(data);
        let excess = self.console_tail.len().saturating_sub(MAX_CONSOLE_TAIL);
        self.console_tail.drain(..excess);
        // The guest must not fill the disk of the host.
        let n = data.len().min(MAX_CONSOLE_FILE - self.console_size);
        if let Some(file) = &mut self.console_file
            && file.write_all(&data[..n]).is_ok()
        {
            self.console_size += n;
        }
    }

    /// Reads the name of a guest stream, a byte at a time so that what
    /// follows stays in the stream, which may go to `krunmon exec`. Returns
    /// whether it is done.
    fn on_new_stream(&mut self, i: usize) -> bool {
        let new = &mut self.new_streams[i];
        loop {
            let mut byte = [0];
            match read(&new.stream, &mut byte) {
                ReadResult::Data(_) => {
                    new.name.push(byte[0]);
                    if byte[0] == b'\n' || new.name.len() > MAX_STREAM_NAME {
                        return true;
                    }
                }
                ReadResult::Nothing => return false,
                ReadResult::Eof => return true,
            }
        }
    }

    fn identify(&mut self, new: NewStream) {
        let Some(name) = new
            .name
            .strip_suffix(b"\n")
            .and_then(|name| std::str::from_utf8(name).ok())
        else {
            return;
        };
        if let Some((kind, session)) = name.split_once(' ') {
            return self.on_exec_stream(kind, session, new.stream);
        }
        match name {
            "control" if self.control.is_none() && matches!(self.state, State::Starting(_)) => {
                self.control = Some(LineConn::new(new.stream));
                self.send_size();
                self.on_control_lines();
            }
            "stdin" if self.stdin.is_none() && self.cfg.stdin => self.stdin = Some(new.stream),
            "stdout" if self.stdout.is_none() && !self.stdout_eof => {
                self.stdout = Some(new.stream);
            }
            "stderr" if self.stderr.is_none() && !self.stderr_eof => {
                self.stderr = Some(new.stream);
            }
            _ => {} // not from our init
        }
    }

    /// Sends the terminal size that Podman asked for to the guest.
    fn send_size(&mut self) {
        if let (true, Some((height, width)), Some(control)) =
            (self.cfg.terminal, self.size, &mut self.control)
        {
            control.send(&GuestRequest::Resize { height, width });
        }
    }

    fn on_exec_stream(&mut self, kind: &str, session: &str, stream: UnixStream) {
        let Some(exec) = self.execs.get_mut(session) else {
            return; // its krunmon exec is gone
        };
        let Some(&kind) = exec.kinds.iter().find(|&&k| k == kind) else {
            return;
        };
        exec.streams.entry(kind).or_insert(stream);
        self.complete_exec(session);
    }

    /// Passes the streams of an exec session to its krunmon exec once the
    /// guest has opened them all, or the error of the guest.
    fn complete_exec(&mut self, session: &str) {
        let Some(exec) = self.execs.get(session) else {
            return;
        };
        let done = match &exec.reply {
            Some(error) => !error.is_empty() || exec.streams.len() == exec.kinds.len(),
            None => false,
        };
        if !done {
            return;
        }
        let Some(mut exec) = self.execs.remove(session) else {
            return;
        };
        let error = exec.reply.take().unwrap_or_default();
        if !error.is_empty() {
            return self.reply(exec.client, &error);
        }
        let Some(client) = self.ctl_clients.remove(&exec.client) else {
            return;
        };
        let reply = ExecReply {
            error: String::new(),
            streams: exec.kinds.iter().map(|k| k.to_string()).collect(),
        };
        let fds: Vec<RawFd> = exec
            .kinds
            .iter()
            .filter_map(|k| exec.streams.get(k))
            .map(AsRawFd::as_raw_fd)
            .collect();
        let mut line = serde_json::to_vec(&reply).unwrap_or_default();
        line.push(b'\n');
        // Nothing else was sent to the client, so there is room for this.
        let _ = client.stream.set_nonblocking(false);
        let sent = fdpass::send(&client.stream, &line, &fds);
        let _ = client.stream.set_nonblocking(true);
        match sent {
            Ok(_) => self.handoffs.push(HandOff {
                client: client.stream,
                _streams: exec.streams.into_values().collect(),
            }),
            Err(e) => self.console_log(
                format!("krunmon: passing the streams of an exec session: {e}\n").as_bytes(),
            ),
        }
    }

    /// Fails the exec sessions that wait, as the guest is gone.
    fn fail_execs(&mut self) {
        self.exec_requests.clear();
        for exec in std::mem::take(&mut self.execs).into_values() {
            self.reply(exec.client, "the container is not running");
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
            for client in std::mem::take(&mut self.pending).into_values() {
                self.reply(client, "the container has exited");
            }
            self.fail_execs();
        }
    }

    fn on_control_lines(&mut self) {
        while let Some(line) = self.control.as_mut().and_then(LineConn::next_line) {
            match serde_json::from_slice(&line) {
                Ok(event) => self.on_event(event),
                Err(e) => self.console_log(format!("krunmon: bad event: {e}\n").as_bytes()),
            }
        }
    }

    fn on_event(&mut self, event: GuestEvent) {
        match event {
            GuestEvent::Started => {
                if let State::Starting(client) = self.state {
                    self.state = State::Running;
                    self.kill_vm_at = None;
                    self.timeout_at = self.cfg.timeout.map(|t| Instant::now() + t);
                    self.reply(client, "");
                }
            }
            GuestEvent::Failed { error } => {
                if let State::Starting(client) = self.state {
                    self.state = State::Failed;
                    self.reply(client, &error);
                }
            }
            GuestEvent::Exited { code, oom } => {
                if matches!(self.state, State::Running) {
                    self.state = State::Exited { code, oom };
                    self.timeout_at = None;
                    self.kill_vm_at = None;
                }
            }
            GuestEvent::Reply { id, error } => {
                if let Some(session) = self.exec_requests.remove(&id) {
                    if let Some(exec) = self.execs.get_mut(&session) {
                        exec.reply = Some(error);
                        self.complete_exec(&session);
                    }
                } else if let Some(client) = self.pending.remove(&id) {
                    self.reply(client, &error);
                }
            }
        }
    }

    /// Lets the guest power off once nothing is left to read.
    fn check_power_off(&mut self) {
        let drained = match self.state {
            State::Exited { .. } => self.stdout_eof && self.stderr_eof,
            State::Failed => true,
            _ => false,
        };
        if drained
            && !self.power_off_sent
            && let Some(control) = &mut self.control
        {
            control.send(&GuestRequest::PowerOff);
            self.power_off_sent = true;
            self.kill_vm_at = Some(Instant::now() + POWER_OFF_TIMEOUT);
        }
    }

    fn check_deadlines(&mut self) {
        let now = Instant::now();
        if self.timeout_at.is_some_and(|t| t <= now) {
            self.timeout_at = None;
            self.timed_out = true;
            self.send_kill(libc::SIGKILL, false, None);
            self.kill_vm_at = Some(now + POWER_OFF_TIMEOUT);
        }
        if self.kill_vm_at.is_some_and(|t| t <= now) {
            self.kill_vm();
        }
    }

    fn kill_vm(&mut self) {
        self.kill_vm_at = None;
        if let Some(vmm) = &mut self.vmm
            && !vmm.exited
        {
            self.vm_killed = true;
            let _ = vmm.child.kill();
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
                self.output(output, &buf[..n]);
                self.credit.took(output, n);
            }
            ReadResult::Nothing => {}
            ReadResult::Eof => match output {
                Output::Stdout => {
                    self.stdout = None;
                    self.stdout_eof = true;
                }
                Output::Stderr => {
                    self.stderr = None;
                    self.stderr_eof = true;
                }
            },
        }
    }

    /// Grants the guest credit for the output that left, unless attached
    /// clients fall behind.
    fn grant_credit(&mut self) {
        let behind = self
            .attach_clients
            .iter()
            .any(|c| c.output.len() > MAX_BACKLOG);
        let Some(control) = &mut self.control else {
            return;
        };
        for (output, bytes) in self.credit.grant(behind) {
            control.send(&GuestRequest::Credit {
                stream: output.name().into(),
                bytes,
            });
        }
    }

    /// Logs output of the container and sends it to attached clients.
    fn output(&mut self, output: Output, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let logged = match &mut self.log {
            Log::None => Ok(()),
            Log::Passthrough => match output {
                Output::Stdout => io::stdout()
                    .write_all(data)
                    .and_then(|()| io::stdout().flush()),
                Output::Stderr => io::stderr().write_all(data),
            },
            Log::K8s(log) => log.write(output, data),
        };
        if let Err(e) = logged {
            self.console_log(format!("krunmon: logging: {e}\n").as_bytes());
        }
        for client in &mut self.attach_clients {
            client.push(output, data);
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
                // As with Docker, a terminal stays open for the next client.
                if !self.cfg.terminal {
                    self.stdin_eof = true;
                    self.check_stdin_eof();
                }
            }
        }
        true
    }

    fn on_ctl_client(&mut self, id: u64) {
        let Some(client) = self.ctl_clients.get_mut(&id) else {
            return;
        };
        let open = client.output.flush(&client.stream).is_ok() && client.fill();
        while let Some(line) = self.ctl_clients.get_mut(&id).and_then(LineConn::next_line) {
            match serde_json::from_slice(&line) {
                Ok(request) => self.on_request(id, request),
                Err(e) => self.reply(id, &format!("invalid request: {e}")),
            }
        }
        if !open {
            self.ctl_clients.remove(&id);
            // Its exec session no longer needs streams.
            self.execs.retain(|_, exec| exec.client != id);
        }
    }

    fn on_request(&mut self, client: u64, request: CtlRequest) {
        match request {
            CtlRequest::Start => {
                if !matches!(self.state, State::Created) {
                    return self.reply(client, "the container was started before");
                }
                match self.start_vmm() {
                    Ok(vmm) => {
                        self.vmm = Some(vmm);
                        self.kill_vm_at = Some(Instant::now() + START_TIMEOUT);
                        self.state = State::Starting(client);
                    }
                    Err(e) => {
                        self.state = State::Failed;
                        self.reply(client, &format!("starting the VMM: {e}"));
                    }
                }
            }
            CtlRequest::Kill { signal, all } => {
                if matches!(self.state, State::Running) {
                    self.send_kill(signal, all, Some(client));
                } else {
                    self.reply(client, "the container is not running");
                }
            }
            CtlRequest::Terminate => {
                self.kill_vm();
                self.reply(client, "");
            }
            CtlRequest::Delete => {
                if matches!(self.state, State::Created) {
                    self.state = State::Failed;
                    self.reply(client, "");
                } else {
                    self.reply(client, "the container was started");
                }
            }
            CtlRequest::Exec {
                session,
                terminal,
                stdin,
                config,
            } => self.exec(client, session, terminal, stdin, config),
        }
    }

    /// Asks the guest to run a command for an exec session.
    fn exec(
        &mut self,
        client: u64,
        session: String,
        terminal: bool,
        stdin: bool,
        config: serde_json::Value,
    ) {
        if session.is_empty() || !session.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return self.reply(client, "invalid exec session ID");
        }
        if self.execs.contains_key(&session) || self.execs.len() >= MAX_PENDING_EXECS {
            return self.reply(client, "too many exec sessions are starting");
        }
        let Some(control) = self
            .control
            .as_mut()
            .filter(|_| matches!(self.state, State::Running))
        else {
            return self.reply(client, "the container is not running");
        };
        let id = self.next_request;
        self.next_request += 1;
        control.send(&GuestRequest::Exec {
            id,
            session: session.clone(),
            terminal,
            stdin,
            config,
        });
        let mut kinds = vec![EXEC_CONTROL, EXEC_STDOUT];
        if !terminal {
            kinds.push(EXEC_STDERR);
        }
        if stdin {
            kinds.push(EXEC_STDIN);
        }
        self.exec_requests.insert(id, session.clone());
        self.execs.insert(
            session,
            PendingExec {
                client,
                kinds,
                streams: HashMap::new(),
                reply: None,
            },
        );
    }

    fn reply(&mut self, client: u64, error: &str) {
        if let Some(client) = self.ctl_clients.get_mut(&client) {
            client.send(&CtlReply {
                error: error.into(),
            });
            let _ = client.output.flush(&client.stream);
        }
    }

    fn send_kill(&mut self, signal: i32, all: bool, client: Option<u64>) {
        let Some(control) = &mut self.control else {
            if let Some(client) = client {
                self.reply(client, "the container has exited");
            }
            return;
        };
        let id = self.next_request;
        self.next_request += 1;
        if let Some(client) = client {
            self.pending.insert(id, client);
        }
        control.send(&GuestRequest::Kill { id, signal, all });
    }

    fn start_vmm(&mut self) -> io::Result<Vmm> {
        let config = std::fs::read(&self.cfg.vm_config)?;
        let config: VmConfig = serde_json::from_slice(&config).map_err(io::Error::other)?;
        for disk in config.disks.iter().filter(|disk| disk.lock) {
            let file = File::options().read(true).write(true).open(&disk.path)?;
            // SAFETY: flock has no memory effects.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::other(format!(
                    "{} is in use by another container",
                    disk.path
                )));
            }
            self.disk_locks.push(file);
        }
        let mut network_fds = Vec::new();
        for network in &config.networks {
            let (conn, fd) = crate::network::attach(network).map_err(|e| {
                io::Error::other(format!(
                    "attaching to the network of {}: {e}",
                    network.socket
                ))
            })?;
            self.network_conns.push(conn);
            network_fds.push(fd);
        }

        let (r, w) = util::pipe()?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("vmm")
            .arg(&self.cfg.vm_config)
            .stdin(Stdio::from(r))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let raw_fds: Vec<i32> = network_fds.iter().map(|fd| fd.as_raw_fd()).collect();
        // SAFETY: dup2 is async-signal-safe, and the descriptors are open.
        unsafe {
            command.pre_exec(move || {
                // Above the targets first, so that none is overwritten.
                let base = FIRST_NETWORK_FD + raw_fds.len() as i32 + 64;
                for (i, &fd) in raw_fds.iter().enumerate() {
                    util::check(libc::dup2(fd, base + i as i32))?;
                }
                for i in 0..raw_fds.len() as i32 {
                    util::check(libc::dup2(base + i, FIRST_NETWORK_FD + i))?;
                    libc::close(base + i);
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        drop(network_fds);
        let console = child.stderr.take();
        if let Some(console) = &console {
            util::set_nonblocking(console.as_raw_fd())?;
        }
        Ok(Vmm {
            child,
            console,
            _lifeline: w,
            exited: false,
        })
    }

    fn finish(&mut self) -> io::Result<()> {
        let status = match self.state {
            State::Exited { code, oom } => Some((code, oom)),
            State::Running => Some((
                if self.vm_killed {
                    EXIT_CODE_KILLED
                } else {
                    EXIT_CODE_UNKNOWN
                },
                false,
            )),
            State::Starting(client) => {
                let tail: Vec<u8> = self.console_tail.iter().copied().collect();
                let tail = String::from_utf8_lossy(&tail);
                self.reply(
                    client,
                    &format!("the VM ended before the container ran: {}", tail.trim()),
                );
                None
            }
            State::Created | State::Failed => None,
        };

        // Podman may start the container again from now on, with another
        // krunmon that creates these.
        for name in [CTL_SOCKET, ATTACH_SOCKET, VSOCK_SOCKET] {
            let _ = std::fs::remove_file(name);
        }
        for client in self.ctl_clients.values_mut() {
            let _ = client.stream.set_nonblocking(false);
            let _ = client
                .stream
                .set_write_timeout(Some(crate::io::FLUSH_TIMEOUT));
            let _ = client.output.flush(&client.stream);
        }
        let Some((code, oom)) = status else {
            return Ok(()); // there was no container
        };

        let code = if self.timed_out {
            EXIT_CODE_TIMEOUT
        } else {
            code
        };
        if oom {
            util::write_atomic(&self.cfg.persist_dir.join("oom"), "")?;
        }
        let written = [
            self.cfg.persist_dir.join("exit"),
            self.cfg.exit_dir.join(&self.cfg.id),
        ]
        .map(|path| util::write_atomic(&path, &code.to_string()));
        for client in &mut self.attach_clients {
            client.flush_last();
        }
        self.attach_clients.clear();

        spawn_exit_command(&self.cfg.exit_command, None)?;
        for result in written {
            result?;
        }
        Ok(())
    }
}
