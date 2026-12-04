#!/usr/bin/env bash
# Prepares a directory with krunmon and the files that its VMs boot from,
# laid out as Podman looks for them:
#
#   $VMFILES/krunmon
#   $VMFILES/krun/kernel               arm64 kernel of Kata Containers
#   $VMFILES/krun/initramfs.cpio.gz    guest init of Podman, and crun
#   $VMFILES/krun/upper-template.ext4  empty ext4 file system for writable layers
#
# Usage: contrib/prepare-vm-files.sh
#
# Needs: curl, zstd, Go, a checkout of Podman's macos-krun branch in
# PODMAN_SRC (default ../podman), and ssh access to a Linux host with mkfs.ext4
# in LINUX_HOST, for the template. Files that exist are kept: delete one to
# make it again.
set -euo pipefail

KATA_VERSION=4.4.0
KATA_SHA256=9dd4407d4b756858fe9ce33322a605f5a932743839a8ec47108e8513dcc3aaa3
CRUN_VERSION=1.31
CRUN_SHA256=2fd023c8a110edd31a2eb2617a3d7633d2615364938250c89cb13fffd9f0ed38
TEMPLATE_SIZE=64G

krunmon_src=$(cd "$(dirname "$0")/.." && pwd)
podman_src=${PODMAN_SRC:-$krunmon_src/../podman}
target_dir=$(cd "${VMFILES:-$krunmon_src/target/release/}" && pwd)
mkdir -p "$target_dir/krun"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

say() { echo "==> $*" >&2; }

# The kernel is in the static release of Kata Containers, an archive of
# about 700 MB. It is read as a stream, so only the kernel is written to disk.
kernel() {
    local out=$target_dir/krun/kernel
    [[ -e $out ]] && return
    say "Downloading Kata Containers $KATA_VERSION for its kernel"
    local url=https://github.com/kata-containers/kata-containers/releases/download/$KATA_VERSION/kata-static-$KATA_VERSION-arm64.tar.zst
    mkfifo "$work/archive"
    shasum -a 256 <"$work/archive" >"$work/sha256" &
    local sum=$!
    mkdir "$work/kata"
    curl -fL --progress-bar "$url" | tee "$work/archive" | zstd -dcq |
        tar -xf - -C "$work/kata" --include '*/share/kata-containers/vmlinux*'
    wait "$sum"
    if [[ $(cut -d' ' -f1 "$work/sha256") != "$KATA_SHA256" ]]; then
        echo "the Kata Containers archive does not have the expected sha256" >&2
        exit 1
    fi
    # vmlinux.container is a link to the raw Image that containers use.
    local link
    link=$(find "$work/kata" -name vmlinux.container)
    cp "$(dirname "$link")/$(readlink "$link")" "$out"
}

# The template is created on Linux, as macOS has no mkfs.ext4. It is sparse,
# and travels as a sparse tar of a few hundred KB.
template() {
    local out=$target_dir/krun/upper-template.ext4
    [[ -e $out ]] && return
    if [[ -z ${LINUX_HOST:-} ]]; then
        echo "set LINUX_HOST to a Linux host that ssh can reach, to create the disk template" >&2
        exit 1
    fi
    say "Creating the disk template on $LINUX_HOST"
    # Inode tables are initialised by the guest, so the file stays sparse.
    # shellcheck disable=SC2087 # expanded here on purpose
    ssh "$LINUX_HOST" bash -s <<SCRIPT | tar -xzf - -C "$work"
set -euo pipefail
d=\$(mktemp -d)
trap 'rm -rf "\$d"' EXIT
truncate -s $TEMPLATE_SIZE "\$d/upper-template.ext4"
mkfs.ext4 -q -F -m 0 -E lazy_itable_init=1,lazy_journal_init=1,nodiscard -L upper "\$d/upper-template.ext4"
tar -C "\$d" -Scz upper-template.ext4
SCRIPT
    chmod 0444 "$work/upper-template.ext4"
    mv "$work/upper-template.ext4" "$out"
}

initramfs() {
    local out=$target_dir/krun/initramfs.cpio.gz
    [[ -e $out ]] && return
    if [[ ! -x $podman_src/contrib/krun/mkinitramfs.sh ]]; then
        echo "$podman_src is not a checkout of Podman's macos-krun branch: set PODMAN_SRC" >&2
        exit 1
    fi
    say "Downloading crun $CRUN_VERSION"
    local crun=$work/crun
    curl -fsSL -o "$crun" "https://github.com/containers/crun/releases/download/$CRUN_VERSION/crun-$CRUN_VERSION-linux-arm64-disable-systemd"
    echo "$CRUN_SHA256  $crun" | shasum -a 256 -c --status ||
        { echo "crun does not have the expected sha256" >&2; exit 1; }
    say "Building the initramfs from $podman_src"
    "$podman_src/contrib/krun/mkinitramfs.sh" "$crun" "$out"
}

krunmon() {
    local out=$target_dir/krunmon
    [[ -e $out ]] && return
    say "Building krunmon"
    make -C "$krunmon_src" >/dev/null
    local built=$krunmon_src/target/release/krunmon
    [[ $built -ef $target_dir/krunmon ]] || install -m 0755 "$built" "$target_dir/krunmon"
}

template
kernel
initramfs
krunmon
say "Done: use $target_dir as a helper binary directory"
