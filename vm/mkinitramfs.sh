#!/bin/sh
# Assemble the kire guest initramfs (newc cpio, gzip):
#
#   vm/mkinitramfs.sh INIT_BINARY BUSYBOX MKE2FS OUT.gz
#
# Contents: /init, /bin/busybox, /sbin/mke2fs, the empty directories the init
# mounts on, and busybox links for the applets listed in APPLETS (default:
# what the init runs plus a shell for debugging). Reproducible: sorted,
# owner 0:0, every mtime SOURCE_DATE_EPOCH (default 0), gzip without name or
# time. Needs only sh, coreutils, find, sort, cpio and gzip.
set -eu

[ $# = 4 ] || { echo "usage: $0 INIT_BINARY BUSYBOX MKE2FS OUT.gz" >&2; exit 2; }
INIT=$(realpath "$1") BUSYBOX=$(realpath "$2") MKE2FS=$(realpath "$3") OUT=$4
APPLETS=${APPLETS:-sh gzip gunzip zcat tar}
EPOCH=${SOURCE_DATE_EPOCH:-0}

case $OUT in /*) ;; *) OUT=$PWD/$OUT ;; esac
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
umask 022

cd "$STAGE"
mkdir -p bin sbin dev proc sys run tmp newroot etc
chmod 1777 tmp
install -m 0755 "$INIT" init
install -m 0755 "$BUSYBOX" bin/busybox
install -m 0755 "$MKE2FS" sbin/mke2fs
for a in $APPLETS; do
    ln -s busybox "bin/$a"
done
# mke2fs reads /etc/mke2fs.conf when present; without it the built-in
# defaults apply, which is what we want. /etc stays empty.

# newc entry: name, mode, rdevmajor, rdevminor (no data), padded to 4 bytes.
newc() {
    printf '070701%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%s\0' \
        0 "$2" 0 0 1 "$EPOCH" 0 0 0 "$3" "$4" $((${#1} + 1)) 0 "$1"
    # 110-byte header + name + NUL, rounded up to a multiple of 4
    pad=$(( (4 - (110 + ${#1} + 1) % 4) % 4 ))
    [ $pad = 0 ] || head -c $pad /dev/zero
}

find . -exec touch -h -d "@$EPOCH" {} +
{
    find . -mindepth 1 -printf '%P\n' | LC_ALL=C sort |
        cpio --quiet -o -H newc -R 0:0 --reproducible
    # /dev/console (c 5 1) so PID 1 starts with stdio; making the node on
    # disk would need root, so append it as a second archive (the kernel
    # unpacks concatenated archives).
    newc dev/console $((0020600)) 5 1
    newc TRAILER!!! 0 0 0
} | gzip -n -9 >"$OUT.tmp"
mv "$OUT.tmp" "$OUT"
