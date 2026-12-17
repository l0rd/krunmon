//! The process that runs the VM.

use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;

use krun::{
    BlockDevice, ConsoleDevice, DeviceManager, DiskFormat, FsDevice, KernelFormat,
    MmioDeviceManager, NetDevice, NetFlags, Payload, PermissionSemantics, RngDevice, SyncMode,
    TsiFlags, VmmBuilder, VsockDevice,
};

use crate::protocol::{FIRST_NETWORK_FD, PORT, VSOCK_SOCKET, VmConfig};

/// The CID of the guest. It only needs to be unique within the VM.
const GUEST_CID: u64 = 3;

/// The only feature of virtio-net that the switch supports: its frames have
/// complete checksums and are not larger than the MTU.
const VIRTIO_NET_F_MAC: u32 = 1 << 5;

const CMDLINE: &str = "console=hvc0 quiet panic=-1";

/// Writes libkrun's errors to standard error, which is the log.
struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: Logger = Logger;

pub fn run(args: &[String]) -> Result<(), String> {
    let [path] = args else {
        return Err("usage: krunmon vmm CONFIG".into());
    };
    // Standard input is a pipe from the monitor: the VM ends with it.
    std::thread::spawn(|| {
        let _ = io::stdin().read(&mut [0]);
        // SAFETY: no destructors or handlers matter once the monitor is gone.
        unsafe { libc::_exit(1) }
    });

    let config = std::fs::read(path).map_err(|e| format!("reading {path}: {e}"))?;
    let config: VmConfig =
        serde_json::from_slice(&config).map_err(|e| format!("parsing {path}: {e}"))?;
    run_vm(&config).map_err(|e| format!("running the VM: {e}"))
}

fn run_vm(config: &VmConfig) -> Result<(), Box<dyn std::error::Error>> {
    log::set_logger(&LOGGER).map_err(|e| e.to_string())?;
    log::set_max_level(log::LevelFilter::Error);

    let mut devices = MmioDeviceManager::new();

    let mut console = ConsoleDevice::builder();
    // The guest console goes to the log, which is standard error.
    console.add_default_console(None, None, None)?;
    devices.add(console.build()?);
    devices.add(RngDevice::new()?);

    for disk in &config.disks {
        let mut device = BlockDevice::new(&disk.id, Path::new(&disk.path), DiskFormat::Raw)?;
        device.set_read_only(disk.read_only);
        if !disk.read_only {
            device.set_sync_mode(SyncMode::Relaxed);
        }
        devices.add(device);
    }

    for share in &config.shares {
        let mut device = if share.read_only {
            FsDevice::new_read_only(&share.tag, Path::new(&share.path))?
        } else {
            FsDevice::new(&share.tag, Path::new(&share.path))?
        };
        if share.read_only {
            // The files belong to the macOS user: show them as root's.
            device.set_permission_semantics(PermissionSemantics::LinuxSimplifiedFixedOwner)?;
            device.set_fixed_owner(0, 0)?;
        }
        devices.add(device);
    }

    for (i, network) in config.networks.iter().enumerate() {
        let mac = network
            .mac_bytes()
            .ok_or_else(|| format!("invalid MAC address {}", network.mac))?;
        // SAFETY: the monitor passes the socket of each network in order.
        let fd = unsafe { OwnedFd::from_raw_fd(FIRST_NETWORK_FD + i as i32) };
        devices.add(NetDevice::new_unixgram_fd(
            &format!("net{i}"),
            fd,
            mac,
            VIRTIO_NET_F_MAC,
            NetFlags::empty(),
        )?);
    }

    let mut vsock = VsockDevice::new(GUEST_CID, TsiFlags::empty())?;
    vsock.add_unix_port(PORT, Path::new(VSOCK_SOCKET), false);
    devices.add(vsock);

    let payload = Payload::load_external(
        Path::new(&config.kernel),
        KernelFormat::Raw,
        Some(Path::new(&config.initramfs)),
        CMDLINE,
    )?;
    let mut builder = VmmBuilder::new();
    builder
        .vcpus(config.cpus)?
        .ram_mib(config.memory_mib)?
        .payload(payload)
        .devices(devices);
    // It only returns if the VM fails to start.
    match builder.build()?.run_and_exit()? {}
}
