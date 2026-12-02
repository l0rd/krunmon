#!/usr/bin/env bash
# Runs a command in an Alpine Linux container with krunmon alone, without
# Podman: it does by hand what Podman does to create and start a container.
#
# Usage: contrib/run-alpine.sh LIBEXEC [COMMAND...]
#
# LIBEXEC is a directory made by contrib/prepare-vm-files.sh. COMMAND defaults
# to `cat /etc/os-release`. The container keeps its writable disk in
# STATE (default ./krun-example), so a second run sees the changes of the first.
#
# Needs: curl and Go, to download Alpine's root filesystem and convert it to an
# ext4 image with tar2ext4.
set -euo pipefail

ALPINE_VERSION=3.24.4
ALPINE_SHA256=4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de
TAR2EXT4=github.com/Microsoft/hcsshim/cmd/tar2ext4@v0.14.1

if [[ $# -lt 1 ]]; then
    sed -n '2,/^set /p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
    exit 2
fi
libexec=$(cd "$1" && pwd)
shift
[[ $# -gt 0 ]] || set -- cat /etc/os-release
krunmon=$libexec/krunmon
mkdir -p "${STATE:-krun-example}"
state=$(cd "${STATE:-krun-example}" && pwd)
id=alpine

# The image: one layer, as an ext4 image. Podman's ext4img graph driver makes
# one per layer of an image.
layer=$state/layer.ext4
if [[ ! -e $layer ]]; then
    echo "==> Downloading Alpine $ALPINE_VERSION" >&2
    tarball=$state/alpine.tar.gz
    curl -fsSL -o "$tarball" "https://dl-cdn.alpinelinux.org/alpine/v${ALPINE_VERSION%.*}/releases/aarch64/alpine-minirootfs-$ALPINE_VERSION-aarch64.tar.gz"
    echo "$ALPINE_SHA256  $tarball" | shasum -a 256 -c --status ||
        { echo "Alpine's root filesystem does not have the expected sha256" >&2; exit 1; }
    echo "==> Converting it to an ext4 image" >&2
    gunzip -c "$tarball" >"$state/alpine.tar"
    go run "$TAR2EXT4" -i "$state/alpine.tar" -o "$layer"
    rm "$tarball" "$state/alpine.tar"
fi

# The writable disk of the container: an APFS clone of the template.
upper=$state/upper.ext4
[[ -e $upper ]] || cp -c "$libexec/krun/upper-template.ext4" "$upper"
chmod 0600 "$upper"

# What the guest reads, in a directory that it sees read-only: the OCI runtime
# spec, which crun runs in the guest, and what krun-init needs besides it.
guest=$state/guest
mkdir -p "$guest"
args=$(printf '"%s",' "$@")
caps='"CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_FOWNER","CAP_FSETID","CAP_KILL","CAP_NET_BIND_SERVICE","CAP_SETFCAP","CAP_SETGID","CAP_SETPCAP","CAP_SETUID","CAP_SYS_CHROOT"'
cat >"$guest/config.json" <<JSON
{
  "ociVersion": "1.0.0",
  "process": {
    "args": [${args%,}],
    "env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "TERM=xterm"],
    "cwd": "/",
    "user": {"uid": 0, "gid": 0},
    "capabilities": {"bounding": [$caps], "effective": [$caps], "permitted": [$caps]},
    "rlimits": [{"type": "RLIMIT_NOFILE", "hard": 1048576, "soft": 1048576}]
  },
  "root": {"path": "rootfs"},
  "hostname": "$id",
  "mounts": [
    {"destination": "/proc", "type": "proc", "source": "proc", "options": ["nosuid", "noexec", "nodev"]},
    {"destination": "/dev", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]},
    {"destination": "/dev/pts", "type": "devpts", "source": "devpts", "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]},
    {"destination": "/dev/shm", "type": "tmpfs", "source": "shm", "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]},
    {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]},
    {"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup", "options": ["nosuid", "noexec", "nodev", "relatime", "ro"]}
  ],
  "linux": {
    "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}, {"type": "cgroup"}],
    "maskedPaths": ["/proc/acpi", "/proc/kcore", "/proc/keys", "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats", "/proc/sched_debug", "/proc/scsi", "/sys/firmware"],
    "readonlyPaths": ["/proc/asound", "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"]
  }
}
JSON
cat >"$guest/guest.json" <<JSON
{"layers": ["layer0"], "upper": "upper"}
JSON

# The VM: the disks are found by their IDs in the guest.
cat >"$state/vm.json" <<JSON
{
  "kernel": "$libexec/krun/kernel",
  "initramfs": "$libexec/krun/initramfs.cpio.gz",
  "cpus": 1,
  "memory_mib": 512,
  "disks": [
    {"id": "layer0", "path": "$layer", "read_only": true},
    {"id": "upper", "path": "$upper", "read_only": false}
  ],
  "shares": [{"tag": "krun", "path": "$guest", "read_only": true}]
}
JSON

# A monitor left by an earlier run that failed would hold the sockets.
run=$state/run
mkdir -p "$run" "$state/exits" "$state/persist"
if [[ -s $run/pid ]] && kill -0 "$(cat "$run/pid")" 2>/dev/null; then
    "$krunmon" ctl "$run/ctl.sock" '{"op":"delete"}' >/dev/null ||
        "$krunmon" ctl "$run/ctl.sock" '{"op":"terminate"}' >/dev/null || true
fi
rm -f "$state/exits/$id"

# Create: krunmon goes to the background and waits for the start request. It
# writes its PID to the file of -p once its sockets are ready.
rm -f "$run/pid"
"$krunmon" -c "$id" -p "$run/pid" --run-dir "$run" --vm-config "$state/vm.json" \
    --exit-dir "$state/exits" --persist-dir "$state/persist" -l passthrough
for _ in $(seq 50); do
    [[ -s $run/pid ]] && break
    sleep 0.1
done

# Start: this boots the VM and returns once the container runs. Its output
# comes on this terminal, as the log driver is passthrough.
if ! reply=$("$krunmon" ctl "$run/ctl.sock" '{"op":"start"}'); then
    echo "the container did not start: $reply" >&2
    echo "the guest console is in $run/console.log" >&2
    exit 125
fi

# Wait for the exit file, which krunmon writes once the VM is gone.
while [[ ! -s $state/exits/$id ]]; do sleep 0.05; done
exit "$(cat "$state/exits/$id")"
