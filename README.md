# krunmon

krunmon runs a Podman container in a [libkrun](https://github.com/libkrun/libkrun)
microVM on macOS and monitors it. It plays the role that conmon has on Linux:
one krunmon per container, started by Podman, with conmon's exit files and
k8s-file log format.

It is two processes:

- The **monitor** starts when Podman creates the container in the runtime. It
  listens on the control and attach sockets in the container's run directory,
  writes the log, and reports how the container ended.
- The **VMM** is a child that the monitor starts when Podman starts the
  container. libkrun ends the process that runs a VM whenever the guest does,
  so it cannot be the monitor.

The guest side (`cmd/krun-init`, `pkg/krun`) is in the Podman repository.
`src/protocol.rs` and `pkg/krun/krun.go` must be kept in sync.

## Build

Needs macOS on Apple silicon, the Xcode command line tools and Rust. Cargo
downloads libkrun and links it statically, so it need not be installed.

    make        # builds and signs target/release/krunmon
    make test
    make clean

libkrun 2.0 is not released, so `Cargo.toml` pins a commit of its main branch.
Renovate updates it every night, and merges the update if it builds. To build
with a local checkout instead (this changes `Cargo.lock`, so restore it after):

    cargo build --release --config 'patch."https://github.com/libkrun/libkrun".libkrun.path="../libkrun/src/libkrun"'

Podman looks for `krunmon` in its helper binary directories, and for `kernel`,
`initramfs.cpio.gz` and `upper-template.ext4` in a `krun` directory next to it.

## Sockets

| Socket in the run directory | Protocol |
| --- | --- |
| `ctl.sock` | From Podman, one JSON object per line: `start`, `kill`, `terminate`, `delete`. Each gets a reply with an `error`, empty on success |
| `attach` | To a client: a 32-bit big-endian length, then a byte (2 stdout, 3 stderr) and the data. From a client: standard input |
| `vsock.sock` | libkrun connects here when the guest connects to vsock port 1024. Each connection starts with a line: `control`, `stdin`, `stdout` or `stderr` |

The guest console is in `console.log` in the run directory.

## TODO

- **GitHub setup.** Install the Renovate app, allow auto-merge, and require the
  `build` check on `main`.
- **CI tests with a VM.** The unit tests do not boot a VM, so a libkrun update
  that builds but does not work is merged. Tests that do need a self-hosted
  runner: GitHub's arm64 macOS runners have no nested virtualization. Until
  then, run the checks of Podman's M2 (`test.sh`) before a release.
- **Release signing.** An ad hoc signature is not enough for a binary that
  users download. Podman's installer signs its binaries again with its own
  identity and the hardened runtime, and is notarized: add krunmon and its
  entitlements to `contrib/pkginstaller` there. Check that krunmon runs with the
  hardened runtime.
