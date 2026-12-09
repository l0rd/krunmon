//! What krunmon, libpod and the guest agree on. The Go side is in pkg/krun of
//! the Podman repository.

use serde::{Deserialize, Serialize};

/// The vsock port that the guest connects to.
pub const PORT: u32 = 1024;

/// Sockets in the run directory.
pub const CTL_SOCKET: &str = "ctl.sock";
pub const ATTACH_SOCKET: &str = "attach";
/// libkrun connects here for each stream that the guest opens.
pub const VSOCK_SOCKET: &str = "vsock.sock";
/// The FIFO in the bundle directory that Podman writes terminal sizes to.
pub const CTL_FIFO: &str = "ctl";

/// The streams of an exec session. The guest names them with the kind, a
/// space and the ID of the session.
pub const EXEC_CONTROL: &str = "exec-control";
pub const EXEC_STDIN: &str = "exec-stdin";
pub const EXEC_STDOUT: &str = "exec-stdout";
pub const EXEC_STDERR: &str = "exec-stderr";

#[derive(Debug, Deserialize)]
pub struct VmConfig {
    pub kernel: String,
    pub initramfs: String,
    pub cpus: u8,
    pub memory_mib: u32,
    pub disks: Vec<Disk>,
    pub shares: Vec<Share>,
    #[serde(default)]
    pub networks: Vec<Network>,
}

/// A network that the VM is attached to, through its switch (krun-net).
#[derive(Debug, Deserialize)]
pub struct Network {
    /// The socket of the switch.
    pub socket: String,
    pub mac: String,
    /// Sent as it is to the switch.
    pub request: serde_json::Value,
}

impl Network {
    /// The MAC address as bytes.
    pub fn mac_bytes(&self) -> Option<[u8; 6]> {
        let mut mac = [0; 6];
        let mut parts = self.mac.split(':');
        for byte in &mut mac {
            *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
        }
        parts.next().is_none().then_some(mac)
    }
}

/// The reply of a switch to a network request.
#[derive(Debug, Deserialize)]
pub struct NetworkReply {
    #[serde(default)]
    pub error: String,
}

/// The first descriptor that the VMM gets for networks, in their order.
pub const FIRST_NETWORK_FD: i32 = 3;

#[derive(Debug, Deserialize)]
pub struct Disk {
    pub id: String,
    pub path: String,
    pub read_only: bool,
    /// Only one VM at a time may use the disk.
    #[serde(default)]
    pub lock: bool,
}

#[derive(Debug, Deserialize)]
pub struct Share {
    pub tag: String,
    pub path: String,
    pub read_only: bool,
}

/// A message from libpod, one JSON object per line.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum CtlRequest {
    /// Boot the VM and run the container. Answered once the container runs.
    Start,
    /// Send a signal to the container.
    Kill {
        signal: i32,
        #[serde(default)]
        all: bool,
    },
    /// End the VM, as if its power was cut.
    Terminate,
    /// Exit, for a container that was not started.
    Delete,
    /// Run a command in the container, for `krunmon exec`. Answered with an
    /// `ExecReply` that comes with the streams of the session.
    Exec {
        session: String,
        #[serde(default)]
        terminal: bool,
        #[serde(default)]
        stdin: bool,
        /// For the guest, which krunmon does not look into.
        config: serde_json::Value,
    },
}

/// The answer to a `CtlRequest`.
#[derive(Debug, Default, Serialize)]
pub struct CtlReply {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// The answer to `CtlRequest::Exec`. On success it comes with a descriptor
/// for each of the streams, in their order.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExecReply {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<String>,
}

/// A message to the guest.
#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum GuestRequest {
    Kill {
        id: u64,
        signal: i32,
        all: bool,
    },
    PowerOff,
    /// Set the size of the terminal of the container. There is no reply.
    Resize {
        height: u16,
        width: u16,
    },
    /// Open the streams of an exec session, and run its command.
    Exec {
        id: u64,
        session: String,
        terminal: bool,
        stdin: bool,
        config: serde_json::Value,
    },
    /// The host took `bytes` more of the output of the container on
    /// `stream`. There is no reply.
    Credit {
        stream: String,
        bytes: u64,
    },
}

/// A message to the guest on the control stream of an exec session. There is
/// no reply.
#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum SessionRequest {
    Kill {
        signal: i32,
    },
    Resize {
        height: u16,
        width: u16,
    },
    /// As `GuestRequest::Credit`, for the output of the session.
    Credit {
        stream: String,
        bytes: u64,
    },
}

/// A message from the guest, on the control stream of the container or of an
/// exec session.
#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum GuestEvent {
    Started,
    Failed {
        #[serde(default)]
        error: String,
    },
    Exited {
        code: i32,
        #[serde(default)]
        oom: bool,
    },
    Reply {
        id: u64,
        #[serde(default)]
        error: String,
    },
}

/// The kind of a message on the attach socket, as in conmon.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Output {
    Stdout = 2,
    Stderr = 3,
}

impl Output {
    pub const ALL: [Output; 2] = [Output::Stdout, Output::Stderr];

    /// The name of the stream in credit requests.
    pub fn name(self) -> &'static str {
        match self {
            Output::Stdout => "stdout",
            Output::Stderr => "stderr",
        }
    }

    fn index(self) -> usize {
        self as usize - Output::Stdout as usize
    }
}

/// How much output of a stream the guest may send that the host did not take
/// yet, as in the guest. The output of the container starts with this credit,
/// and the one of an exec session with none, until `krunmon exec` grants it.
pub const OUTPUT_WINDOW: u64 = 1 << 20;
/// Credit is granted once there is this much to grant.
const CREDIT_BATCH: u64 = OUTPUT_WINDOW / 4;

/// The credit that the host owes the guest for output that it took.
///
/// libkrun writes what the guest sends to the sockets of the host from the
/// thread of the VM, and waits there while a socket is full: a stream that the
/// host stopped reading would stop every stream of the VM. So the host always
/// reads the output, and the guest only sends it within the credit that the
/// host grants. The host grants none while an attached client falls behind,
/// which stops the processes that write the output, and nothing else.
#[derive(Debug, Default)]
pub struct Credit {
    owed: [u64; 2],
}

impl Credit {
    /// Counts output that the host read.
    pub fn took(&mut self, output: Output, n: usize) {
        self.owed[output.index()] += n as u64;
    }

    /// Returns the credit to grant now, unless clients fall behind.
    pub fn grant(&mut self, behind: bool) -> Vec<(Output, u64)> {
        if behind {
            return Vec::new();
        }
        let mut grants = Vec::new();
        for output in Output::ALL {
            let owed = &mut self.owed[output.index()];
            if *owed >= CREDIT_BATCH {
                grants.push((output, std::mem::take(owed)));
            }
        }
        grants
    }
}

#[cfg(test)]
mod tests {
    use super::{CREDIT_BATCH, Credit, Output};

    #[test]
    fn credit() {
        let mut credit = Credit::default();
        credit.took(Output::Stdout, 1000);
        assert!(credit.grant(false).is_empty(), "too little to grant");
        credit.took(Output::Stdout, CREDIT_BATCH as usize);
        credit.took(Output::Stderr, CREDIT_BATCH as usize);
        assert!(credit.grant(true).is_empty(), "clients fall behind");
        assert_eq!(
            credit.grant(false),
            vec![
                (Output::Stdout, CREDIT_BATCH + 1000),
                (Output::Stderr, CREDIT_BATCH)
            ]
        );
        assert!(credit.grant(false).is_empty(), "granted once");
    }
}
