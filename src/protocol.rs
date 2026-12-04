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
}

/// The answer to a `CtlRequest`.
#[derive(Debug, Default, Serialize)]
pub struct CtlReply {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// A message to the guest.
#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum GuestRequest {
    Kill { id: u64, signal: i32, all: bool },
    PowerOff,
}

/// A message from the guest.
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
