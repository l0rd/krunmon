# krunmon

krunmon runs a Podman container in a [libkrun](https://github.com/libkrun/libkrun)
microVM on macOS and monitors it. It plays the role that conmon has on Linux:
one krunmon per container, started by Podman, with conmon's exit files and
k8s-file log format, consistent with libpod's conmon contract.

It is two processes:

- The **monitor** starts when Podman creates the container in the runtime. It
  listens on the control (`ctl.sock`) and attach (`attach`) sockets in the
  container's run directory (host side), writes the log, and reports how the
  container ended.
- The **VMM** is a child that the monitor starts when Podman starts the
  container. libkrun ends the process that runs a VM whenever the guest does,
  so it cannot be the monitor.

`krunmon exec` runs a `podman exec` session, as conmon does: see
[Exec sessions](#exec-sessions).

The guest side (`cmd/krun-init`, `pkg/krun`) is in the Podman repository.
`src/protocol.rs` and `pkg/krun/krun.go` must be kept in sync.

## Build

Needs macOS on Apple silicon, the Xcode command line tools and Rust. Cargo
downloads libkrun and links it statically.

```bash
make        # builds and signs target/release/krunmon
make test
make clean
```

## Getting started

### The files of the VM

A VM boots from three files, which Podman looks for in a `krun` directory next
to `krunmon`, in one of its helper binary directories:

| File | What | From |
| --- | --- | --- |
| `kernel` | arm64 kernel | the static [release of Kata Containers](https://github.com/kata-containers/kata-containers/releases) |
| `initramfs.cpio.gz` | the guest init, `krun-init`, and a static `crun` | Podman's `contrib/krun/mkinitramfs.sh` |
| `upper-template.ext4` | empty, sparse ext4 file system of 64 GiB, which the writable disk of a container is cloned from | `mkfs.ext4`, on Linux |

`contrib/prepare-vm-files.sh` makes them all, and builds `krunmon` next to
them. It downloads Kata Containers (about 700 MB, of which it keeps the 18 MB
kernel) and [`crun`](https://github.com/containers/crun/releases/), needs a
checkout of Podman's `macos-krun` branch, and creates the template on a Linux host
over ssh, as macOS has no `mkfs.ext4`:

```bash
export LINUX_HOST="<hostname>" # mandatory to build upper-template.ext4
export PODMAN_SRC="<path>"     # default is "../podman"
export VMFILES="<path>"        # default is "target/release/"
./contrib/prepare-vm-files.sh
```

### Without Podman

`contrib/run-alpine.sh` runs a command in an Alpine Linux container with
krunmon alone. It downloads Alpine's root filesystem, converts it to an ext4
image with `tar2ext4`, and does what Podman does: it writes the OCI runtime
spec and the configuration of the VM, starts the monitor, asks it to start the
container, and waits for the exit file.

```bash
contrib/run-alpine.sh target/release
contrib/run-alpine.sh target/release sh -c 'echo hello > /hello; uname -a'
contrib/run-alpine.sh target/release cat /hello
```

The container's writable disk is kept in `./krun-example`, so files written by
one run are there in the next. The guest console is in
`krun-example/run/console.log`.

### With Podman

Build Podman's `macos-krun` branch with its native engine and its network
switch, `krun-net`, and point it at the vmfiles directory:

```bash
export CONTAINERS_HELPER_BINARY_DIR="<vmfiles-path>"
make podman
go build -o "$CONTAINERS_HELPER_BINARY_DIR/krun-net" ./cmd/krun-net
./bin/podman run --rm docker.io/library/alpine echo hello
```

The initramfs embeds `krun-init`: make it again when `cmd/krun-init` changes,
or every start fails with "not shared with the guest".

As on Linux, this `podman` runs the native engine by default, and `--remote`
makes it a client.
Pulling needs a `policy.json` in `~/.config/containers` as Podman on macOS
does not install one yet.
Short names such as `alpine` also need a `registries.conf` there.

The VM can be watched using:

```bash
watch -n1 "pgrep -lf 'krunmon vmm'"
```

## Command line

Podman starts the monitor with the options of `conmon` that apply. It forks: the
command returns once the sockets are ready, and the monitor goes on in the
background.

| Option | |
| --- | --- |
| `-c`, `--cid ID` | Container ID, made of letters and digits. Required |
| `--run-dir DIR` | Directory for the sockets and `console.log`, and working directory of the monitor. Required |
| `-b`, `--bundle DIR` | Bundle directory, where the monitor creates conmon's `ctl` FIFO, to which Podman writes terminal sizes |
| `--vm-config FILE` | Configuration of the VM, read on start. Required |
| `--exit-dir DIR` | Where to write the exit code, in a file named after the ID. Required |
| `--persist-dir DIR` | Where to write the exit code in `exit`, and `oom` if the container ran out of memory. Required |
| `-p`, `--container-pidfile FILE` | Where to write the PID of the monitor, once the sockets are ready |
| `-l`, `--log-path DRIVER` | `k8s-file:PATH`, `passthrough` (to the monitor's own output) or `none` (the default) |
| `--log-size-max BYTES` | Start a new log file past this size |
| `--log-max-files N` | Old log files to keep, as `PATH.1` and so on |
| `--log-tag TAG` | Tag for each line of the log |
| `-i` | Pass standard input from attached clients to the container |
| `-t` | The container has a terminal, and all its output is on standard output |
| `--timeout SECONDS` | Kill the container after this long, with exit code -1 |
| `--exit-command PATH`, `--exit-command-arg ARG` | Command to run once the container exited and the VM is gone |

The monitor reads `_OCI_SYNCPIPE` from the environment: the number of a file
descriptor where it writes `{"data": PID}` when it is ready, or
`{"data": -1, "message": "..."}` if it fails.

Other commands:

| Command | |
| --- | --- |
| `krunmon ctl SOCKET REQUEST` | Sends a request to a control socket, and prints the reply. Exits with 1 if the reply has an error |
| `krunmon exec OPTIONS` | Runs an exec session: see below |
| `krunmon vmm FILE` | Runs a VM. Only the monitor starts it |
| `krunmon --version` | |

### The configuration of the VM

`--vm-config` is a JSON file. The IDs of disks are their serial numbers in the
guest, and the guest finds the share of its files by the tag `krun`:

```json
{
  "kernel": "/path/to/krun/kernel",
  "initramfs": "/path/to/krun/initramfs.cpio.gz",
  "cpus": 1,
  "memory_mib": 512,
  "disks": [
    {"id": "layer0", "path": "/path/to/layer.ext4", "read_only": true},
    {"id": "upper", "path": "/path/to/upper.ext4", "read_only": false}
  ],
  "shares": [{"tag": "krun", "path": "/path/to/guest", "read_only": true}],
  "networks": [
    {
      "socket": "/path/to/krun-net/network.sock",
      "mac": "02:00:0a:58:00:02",
      "request": {"op": "attach", "ip": "10.88.0.2", "names": ["web"], "ports": []}
    }
  ]
}
```

A disk with `"lock": true`, such as a disk volume, is locked with `flock` while
the VM runs: a second VM that needs it does not start.

Each network is a switch, `krun-net`, which Podman starts. On start, the monitor
connects to the socket of each switch, sends `request` as a line of JSON, and
gets back a reply and one end of a datagram socket pair. It passes that socket
to the VMM as descriptor 3, 4 and so on, for libkrun's virtio-net device. The VM
stays on the network, with its DNS names and published ports, while the monitor
keeps the connection open. See `NetworkAttachRequest` in Podman's
`pkg/krun/krun.go`.

The shared directory holds `config.json`, the OCI runtime spec, and
`guest.json`, with what the guest needs besides it: the IDs of the layers
(bottom first) and of the writable disk, the user to resolve, where the source
of each bind mount is (a copy in the share, another share, or a disk), the
volumes to prepare, and the network interfaces to configure. See `GuestConfig` in Podman's `pkg/krun/krun.go`.

### Exec sessions

Podman starts `krunmon exec` for each `podman exec`, with the pipes that it
gives conmon for an exec session (`_OCI_SYNCPIPE`, `_OCI_STARTPIPE` and
`_OCI_ATTACHPIPE`). It forks, creates the `attach` socket and the `ctl` FIFO of
the session in its bundle directory, asks the monitor of the container to run
the command, relays the streams of the session, and writes its exit code.

| Option | |
| --- | --- |
| `-c`, `--cid ID` | Container ID. Required |
| `-u`, `--session ID` | Exec session ID, made of letters and digits. Required |
| `--run-dir DIR` | Run directory of the container, where its monitor listens. Required |
| `-b`, `--bundle DIR` | Directory of the session, and working directory. Required |
| `--exit-dir DIR` | Where to write the exit code, in a file named after the container ID. Required |
| `--exec-config FILE` | The process to run, user and privileges: `ExecConfig` in `pkg/krun`. Required |
| `-t`, `-i` | A terminal, and standard input from attached clients |
| `--exit-command PATH`, `--exit-command-arg ARG`, `--exit-delay SECONDS` | Command to run once the session ended |

## Sockets

| Socket in the run directory | Protocol |
| --- | --- |
| `ctl.sock` | From Podman and `krunmon exec`, one JSON object per line: `start`, `kill`, `terminate`, `delete`, `exec`. Each gets a reply with an `error`, empty on success; the reply to `exec` carries the streams of the session |
| `attach` | To a client: a 32-bit big-endian length, then a byte (2 stdout, 3 stderr) and the data. From a client: standard input |
| `vsock.sock` | libkrun connects here when the guest connects to vsock port 1024. Each connection starts with a line: `control`, `stdin`, `stdout` or `stderr`, or for an exec session `exec-control`, `exec-stdin`, `exec-stdout` or `exec-stderr` and its ID |

The guest console is in `console.log` in the run directory.

libkrun sends what the guest writes to a host socket from the thread that runs
the VM, and blocks that thread while the socket is full. So that a slow reader
stalls no other stream, the guest sends output only within a credit of 1 MiB
for each stream, which krunmon grants back on the control stream as it reads,
unless an attached client is more than 256 KiB behind.

## TODO

- **Flow control in libkrun.** With a unix proxy in libkrun that buffers and
  never blocks the VM, output would need no credit.
- **Memory of idle VMs.** An idle alpine VM keeps about 100 MiB resident, of
  which its guest uses about 30 MiB. Try libkrun's balloon device with free page
  reporting, so that the guest gives back the memory that it freed.

- **CI tests with a VM.** The unit tests do not boot a VM, so a libkrun update
  that builds but does not work is merged. Tests that do need a self-hosted
  runner: GitHub's arm64 macOS runners have no nested virtualization. Until
  then, run the checks of Podman's M2 (`test.sh`) before a release.
- **Release signing.** An ad hoc signature is not enough for a binary that
  users download. Podman's installer signs its binaries again with its own
  identity and the hardened runtime, and is notarized: add krunmon and its
  entitlements to `contrib/pkginstaller` there. Check that krunmon runs with the
  hardened runtime.
