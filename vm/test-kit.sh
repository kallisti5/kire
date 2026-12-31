#!/bin/sh
# Boot a built kit's kernel with a test initramfs and check what the guest
# init relies on: virtio-blk disks, named virtio-serial ports, ext4 made by
# the kit's mke2fs, overlayfs, devpts, cgroup2, virtio-net, poweroff.
#
#   vm/test-kit.sh ARCH KERNEL BUSYBOX MKE2FS
#
# Uses KVM when /dev/kvm is usable and the guest arch is the host's, else TCG.
# Prints the guest console and "PASS (<seconds>)" or exits non-zero.
set -eu

ARCH=$1 KERNEL=$2 BUSYBOX=$3 MKE2FS=$4
VM=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT

cat >"$T/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox mkdir -p /proc /sys /dev /mnt /merged
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox --install -s /bin
export PATH=/bin:/sbin
fail() { echo "KIRE-TEST FAIL: $*"; poweroff -f; }
echo "KIRE-TEST up at $(cut -d' ' -f1 /proc/uptime)s"
ls /dev/vda /dev/vdb || fail "virtio disks"
port=
for p in /sys/class/virtio-ports/*; do
    echo "port $(basename "$p"): $(cat "$p/name" 2>/dev/null)"
    [ "$(cat "$p/name" 2>/dev/null)" = kire.ctl ] && port=/dev/$(basename "$p")
done
[ -n "$port" ] || fail "no kire.ctl port"
echo '{"t":"ready"}' >"$port" || fail "write to $port"
/sbin/mke2fs -t ext4 -q -E lazy_itable_init=1 /dev/vda || fail mke2fs
mount -t ext4 /dev/vda /mnt || fail "mount ext4"
mkdir -p /mnt/lower /mnt/upper /mnt/work
echo lower >/mnt/lower/f; echo gone >/mnt/lower/g
mount -t overlay overlay -o lowerdir=/mnt/lower,upperdir=/mnt/upper,workdir=/mnt/work /merged || fail overlay
echo upper >>/merged/f; [ -f /mnt/upper/f ] || fail "overlay copy-up"
rm /merged/g; [ -c /mnt/upper/g ] || fail "overlay whiteout"
mknod /merged/null c 1 3 || fail mknod
umount /merged
mkdir -p /dev/pts /sys/fs/cgroup /dev/shm
mount -t devpts -o newinstance,ptmxmode=0666 devpts /dev/pts || fail devpts
mount -t cgroup2 cgroup2 /sys/fs/cgroup || fail cgroup2
mount -t tmpfs tmpfs /dev/shm || fail tmpfs
ip link set lo up && ip link set eth0 up || fail "eth0"
ip addr add 10.0.2.15/24 dev eth0 && ip route add default via 10.0.2.2 || fail "ip config"
[ -c /dev/hwrng ] || fail "hwrng"
umount /mnt || fail "umount"
echo "KIRE-TEST ok at $(cut -d' ' -f1 /proc/uptime)s"
poweroff -f
EOF
chmod +x "$T/init"
"$VM/mkinitramfs.sh" "$T/init" "$BUSYBOX" "$MKE2FS" "$T/initramfs.gz"
if command -v qemu-img >/dev/null; then
    qemu-img create -q -f qcow2 "$T/disk.qcow2" 1G
else
    # An empty 1 GiB qcow2 v2 image, 64 KiB clusters: header, refcount
    # table, refcount block, L1 table (2 entries).
    python3 -I -c '
import struct, sys
c = 65536
h = struct.pack(">4sIQIIQIIQQIIQ", b"QFI\xfb", 2, 0, 0, 16, 1 << 30, 0, 2, 3 * c, c, 1, 0, 0)
img = bytearray(4 * c)
img[:len(h)] = h
struct.pack_into(">Q", img, c, 2 * c)
for i in range(4):
    struct.pack_into(">H", img, 2 * c + 2 * i, 1)
open(sys.argv[1], "wb").write(img)' "$T/disk.qcow2"
fi
head -c 1M /dev/zero >"$T/vdb.raw"

case $ARCH in
    x86_64) set -- qemu-system-x86_64 -M q35 ;;
    aarch64) set -- qemu-system-aarch64 -M virt ;;
esac
accel=tcg
if [ "$(uname -m)" = "$ARCH" ] && [ -w /dev/kvm ]; then accel=kvm; fi

start=$(date +%s.%N)
timeout 300 "$@" -accel $accel -cpu max -m 512M -smp 2 \
    -nodefaults -no-user-config -nographic -no-reboot \
    -kernel "$KERNEL" -initrd "$T/initramfs.gz" \
    -append "console=hvc0 panic=-1 rdinit=/init" \
    -drive if=none,id=vda,file="$T/disk.qcow2",format=qcow2,file.locking=off -device virtio-blk-pci,drive=vda \
    -drive if=none,id=vdb,file="$T/vdb.raw",format=raw,readonly=on,file.locking=off -device virtio-blk-pci,drive=vdb \
    -device virtio-serial-pci \
    -chardev stdio,id=con -device virtconsole,chardev=con \
    -chardev file,id=ctl,path="$T/ctl.out" -device virtserialport,chardev=ctl,name=kire.ctl \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
    -device virtio-rng-pci </dev/null | tee "$T/console"
end=$(date +%s.%N)

grep -q 'KIRE-TEST ok' "$T/console" || { echo "FAIL: no ok line" >&2; exit 1; }
grep -q '"t":"ready"' "$T/ctl.out" || { echo "FAIL: nothing on kire.ctl" >&2; exit 1; }
echo "PASS ($accel, QEMU start to exit $(echo "$end - $start" | awk '{print $1 - $3}')s)"
