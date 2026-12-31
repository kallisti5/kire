#!/bin/sh
# Build kire-init (static musl) and test it in real QEMU VMs.
#
#   vm/init/test/run-vm.sh [test ...]       (default: all tests)
#
# KIT=dir with `kernel`, `busybox`, `mke2fs` (required; e.g. build/vmkit-x86_64/bin
#     after vm/build-kit.sh x86_64)
# WORK=scratch dir for disks, downloads and per-run logs (vm.log)
# MKINITRAMFS=path to vm/mkinitramfs.sh (default: the one in this repo)
# INIT_DROP=copy the tested binary here when all tests pass
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
CRATE=$(dirname "$HERE")
REPO=$(cd "$CRATE/../.." && pwd)
KIT=${KIT:?set KIT to a directory with kernel, busybox and mke2fs}
WORK=${WORK:-${TMPDIR:-/tmp}/kire-init-test}
MKINITRAMFS=${MKINITRAMFS:-$REPO/vm/mkinitramfs.sh}
CARGO=${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}
mkdir -p "$WORK"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$CRATE/target}
(cd "$CRATE" && "$CARGO" build --release --target x86_64-unknown-linux-musl)
INIT=$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/kire-init

sh "$MKINITRAMFS" "$INIT" "$KIT/busybox" "$KIT/mke2fs" "$WORK/initramfs.gz"
python3 -I "$HERE/vmtest.py" --kit "$KIT" --initramfs "$WORK/initramfs.gz" --work "$WORK" "$@"
if [ -n "${INIT_DROP:-}" ]; then
    mkdir -p "$(dirname "$INIT_DROP")"
    cp "$INIT" "$INIT_DROP.tmp" && mv "$INIT_DROP.tmp" "$INIT_DROP"
    echo "copied to $INIT_DROP"
fi
