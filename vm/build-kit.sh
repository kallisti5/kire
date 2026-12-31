#!/usr/bin/env bash
# Build the kire VM kit for one architecture from pinned sources:
#
#   vm/build-kit.sh x86_64|aarch64
#
# Produces $OUT/kire-vmkit-<N>-<arch>.tar.gz holding kernel, initramfs.gz,
# VERSION and SOURCES (see docs/linux-vm-design.md, "The VM kit").
#
# Environment:
#   KIRE_INIT      path to a static guest init binary; default: build vm/init
#                  with cargo for <arch>-unknown-linux-musl
#   CROSS_COMPILE  toolchain prefix (e.g. aarch64-linux-gnu-) when <arch> is
#                  not the build machine's; CI builds natively without it
#   WORK           build directory (default: build/vmkit-<arch>)
#   DL             download cache (default: build/vmkit-dl)
#   OUT            where the tarball goes (default: build); the exact source
#                  tarballs used are copied to $OUT/sources/
#   REPO_URL       the kire repository named in SOURCES (default: the URL of
#                  the git remote "origin"); CI sets it to its own repository.
#                  SOURCES embeds it, so a rebuild gives an identical tarball
#                  only with the same REPO_URL (and toolchain, see
#                  vm/init/rust-toolchain.toml)
#   JOBS           parallel jobs (default: nproc)
#
# Needs: curl, sha256sum, tar, xz, bzip2, gzip, lz4, cpio, make, gcc, flex, bison,
# libelf and openssl headers, perl. bc is not needed: the kernel build uses
# the busybox built here.
set -euo pipefail

ARCH=${1:?usage: $0 x86_64|aarch64}
VM=$(cd "$(dirname "$0")" && pwd)
ROOT=$(dirname "$VM")
N=$(cat "$VM/VERSION")
WORK=${WORK:-$ROOT/build/vmkit-$ARCH}
DL=${DL:-$ROOT/build/vmkit-dl}
OUT=${OUT:-$ROOT/build}
JOBS=${JOBS:-$(nproc)}
CROSS_COMPILE=${CROSS_COMPILE:-}
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1700000000}
export KBUILD_BUILD_TIMESTAMP="@$SOURCE_DATE_EPOCH" KBUILD_BUILD_USER=kire KBUILD_BUILD_HOST=kire

# Pinned sources. Checksums come from the projects' signed checksum lists
# (kernel.org sha256sums.asc, busybox.net .sha256) or signed tarballs (musl).
LINUX_V=6.12.123
LINUX_URL=https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$LINUX_V.tar.xz
LINUX_SHA=392e4f76ff9c70efabf4dc6d35ed340934b8b8c58e1c02fe8e19c53d842d37d5
BUSYBOX_V=1.38.0
BUSYBOX_URL=https://busybox.net/downloads/busybox-$BUSYBOX_V.tar.bz2
BUSYBOX_SHA=34f9ea6ff8636f2c9241153b9114eefa9e65674a45318ae1ef95bb5f31c53bb2
E2FS_V=1.47.4
E2FS_URL=https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v$E2FS_V/e2fsprogs-$E2FS_V.tar.xz
E2FS_SHA=fd5bf388cbdbe006a3d3b318d983b2948382440acc85a87f1e7d108653e8db0b
MUSL_V=1.2.6
MUSL_URL=https://musl.libc.org/releases/musl-$MUSL_V.tar.gz
MUSL_SHA=d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a

case $ARCH in
    x86_64)  KARCH=x86_64; KIMAGE=arch/x86/boot/bzImage; KTARGET=bzImage ;;
    aarch64) KARCH=arm64;  KIMAGE=arch/arm64/boot/Image;  KTARGET=Image ;;
    *) echo "unknown arch $ARCH" >&2; exit 2 ;;
esac
if [ -z "$CROSS_COMPILE" ] && [ "$(uname -m)" != "$ARCH" ]; then
    echo "building $ARCH on $(uname -m): set CROSS_COMPILE" >&2
    exit 2
fi

log() { printf '== %s\n' "$*" >&2; }

# Run a build step (a command or a function) in a subshell, output in
# $WORK/log/<name>.log; show the tail when it fails. The subshell runs in the
# background so that set -e still applies inside it (it would not in an
# "if !" or "||" context).
quiet() {
    local name=$1
    shift
    mkdir -p "$WORK/log"
    ("$@") >"$WORK/log/$name.log" 2>&1 &
    if ! wait $!; then
        tail -n 60 "$WORK/log/$name.log" >&2
        echo "build step '$name' failed (full log: $WORK/log/$name.log)" >&2
        exit 1
    fi
}

fetch() { # url sha256 -> path of the verified file in $DL
    local url=$1 sha=$2 f
    f=$DL/$(basename "$url")
    mkdir -p "$DL"
    if ! echo "$sha  $f" | sha256sum -c --status 2>/dev/null; then
        log "download $url"
        curl -sSfL --retry 3 -o "$f.part" "$url"
        if ! echo "$sha  $f.part" | sha256sum -c --status; then
            echo "sha256 mismatch for $url" >&2
            exit 1
        fi
        mv "$f.part" "$f"
    fi
    echo "$f"
}

unpack() { # url sha256 dir
    local f
    f=$(fetch "$1" "$2")
    # The sources go out with the kit (GPL): keep the exact files.
    mkdir -p "$OUT/sources"
    cp "$f" "$OUT/sources/"
    if [ ! -d "$WORK/src/$3" ]; then
        mkdir -p "$WORK/src"
        tar -xf "$f" -C "$WORK/src"
    fi
}

REPO_URL=${REPO_URL:-$(git -C "$ROOT" remote get-url origin 2>/dev/null | sed -e 's/\.git$//' -e 's|^git@github.com:|https://github.com/|' || true)}
REPO_URL=${REPO_URL:-"(the kire repository)"}
mkdir -p "$WORK" "$OUT"
rm -rf "$OUT/sources"
unpack "$LINUX_URL" "$LINUX_SHA" "linux-$LINUX_V"
unpack "$BUSYBOX_URL" "$BUSYBOX_SHA" "busybox-$BUSYBOX_V"
unpack "$E2FS_URL" "$E2FS_SHA" "e2fsprogs-$E2FS_V"
unpack "$MUSL_URL" "$MUSL_SHA" "musl-$MUSL_V"
LINUX=$WORK/src/linux-$LINUX_V
SYSROOT=$WORK/musl
BIN=$WORK/bin
mkdir -p "$BIN"

# musl, with the kernel's UAPI headers, for static busybox and mke2fs.
if [ ! -x "$SYSROOT/bin/musl-gcc" ]; then
    log "musl $MUSL_V"
    quiet linux-headers make -C "$LINUX" -j"$JOBS" ARCH=$KARCH CROSS_COMPILE="$CROSS_COMPILE" \
        O="$WORK/linux-hdr" INSTALL_HDR_PATH="$SYSROOT" headers_install
    rm -rf "$WORK/musl-build" && mkdir -p "$WORK/musl-build"
    build_musl() {
        cd "$WORK/musl-build"
        CC="${CROSS_COMPILE}gcc" CROSS_COMPILE="$CROSS_COMPILE" \
            "$WORK/src/musl-$MUSL_V/configure" --prefix="$SYSROOT" --disable-shared
        make -j"$JOBS"
        make install
    }
    quiet musl build_musl
fi
export REALGCC="${CROSS_COMPILE}gcc"
MUSLCC="$SYSROOT/bin/musl-gcc"

# busybox, static.
if [ ! -x "$BIN/busybox" ]; then
    log "busybox $BUSYBOX_V"
    BB=$WORK/src/busybox-$BUSYBOX_V
    build_busybox() {
        make -C "$BB" distclean
        make -C "$BB" defconfig
        # Static for the guest. tc needs the CBQ headers Linux 6.8 removed.
        # The kit's mke2fs is e2fsprogs', not busybox's smaller one.
        sed -i -e 's/^CONFIG_TC=y/# CONFIG_TC is not set/' \
            -e 's/^CONFIG_MKE2FS=y/# CONFIG_MKE2FS is not set/' \
            -e 's/^CONFIG_MKFS_EXT2=y/# CONFIG_MKFS_EXT2 is not set/' \
            -e 's/^# CONFIG_STATIC is not set/CONFIG_STATIC=y/' "$BB/.config"
        make -C "$BB" oldconfig </dev/null
        make -C "$BB" -j"$JOBS" CC="$MUSLCC" CROSS_COMPILE="$CROSS_COMPILE" HOSTCC=gcc busybox
    }
    quiet busybox build_busybox
    cp "$BB/busybox" "$BIN/busybox"
    "${CROSS_COMPILE}strip" "$BIN/busybox"
fi

# mke2fs, static.
if [ ! -x "$BIN/mke2fs" ]; then
    log "e2fsprogs $E2FS_V"
    rm -rf "$WORK/e2fs-build" && mkdir -p "$WORK/e2fs-build"
    host=$(gcc -dumpmachine)
    build_e2fs() {
        cd "$WORK/e2fs-build"
        CC="$MUSLCC" AR="${CROSS_COMPILE}ar" RANLIB="${CROSS_COMPILE}ranlib" \
            LDFLAGS=-static "$WORK/src/e2fsprogs-$E2FS_V/configure" \
            --build="$host" --host="$ARCH-linux-musl" \
            --disable-nls --disable-fuse2fs --disable-debugfs --disable-imager \
            --disable-defrag --disable-tdb --disable-uuidd --disable-e2initrd-helper \
            --without-libarchive --disable-backtrace --disable-mmp
        make -j"$JOBS" libs
        make -C misc -j"$JOBS" mke2fs
    }
    quiet e2fsprogs build_e2fs
    cp "$WORK/e2fs-build/misc/mke2fs" "$BIN/mke2fs"
    "${CROSS_COMPILE}strip" "$BIN/mke2fs"
fi

# The kernel. bc for kernel/time/timeconst comes from the build machine or,
# failing that, the busybox above (it runs here only when building natively).
if [ ! -f "$BIN/kernel" ]; then
    log "linux $LINUX_V"
    KO=$WORK/linux-build
    mkdir -p "$KO" "$WORK/tools"
    if ! command -v bc >/dev/null; then
        [ -z "$CROSS_COMPILE" ] || { echo "the kernel build needs bc" >&2; exit 1; }
        ln -sf "$BIN/busybox" "$WORK/tools/bc"
        export PATH="$WORK/tools:$PATH"
    fi
    kmake() { make -C "$LINUX" O="$KO" ARCH=$KARCH CROSS_COMPILE="$CROSS_COMPILE" -j"$JOBS" "$@"; }
    kmake -s defconfig
    frags="$LINUX/kernel/configs/kvm_guest.config $VM/kernel/kire.config $VM/kernel/$ARCH.config"
    if [ "$ARCH" = aarch64 ]; then
        # Only QEMU's virt board: drop the SoC platforms of the arm64 defconfig.
        grep -o '^CONFIG_ARCH_[A-Z0-9_]*=y' "$KO/.config" |
            grep -v -e '^CONFIG_ARCH_VIRT=' |
            sed 's/^\(CONFIG_[A-Z0-9_]*\)=y/# \1 is not set/' >"$WORK/arm64-trim.config"
        frags="$frags $WORK/arm64-trim.config"
    fi
    (cd "$KO" && ARCH=$KARCH "$LINUX/scripts/kconfig/merge_config.sh" -m .config $frags >/dev/null)
    kmake -s olddefconfig
    # Every option the kire fragments ask for must have survived olddefconfig.
    bad=0
    for f in "$VM/kernel/kire.config" "$VM/kernel/$ARCH.config"; do
        while IFS= read -r line; do
            case $line in
                CONFIG_*=*) grep -qx "$line" "$KO/.config" || { echo "kernel config: $line not set" >&2; bad=1; } ;;
                "# CONFIG_"*" is not set")
                    opt=${line#\# }; opt=${opt%% *}
                    if grep -q "^$opt=" "$KO/.config"; then echo "kernel config: $opt still on" >&2; bad=1; fi ;;
            esac
        done <"$f"
    done
    [ $bad = 0 ] || exit 1
    quiet linux kmake $KTARGET
    cp "$KO/$KIMAGE" "$BIN/kernel"
    cp "$KO/.config" "$BIN/kernel.config"
fi

# The guest init.
if [ -n "${KIRE_INIT:-}" ]; then
    INIT=$KIRE_INIT
    INIT_BUILT="given to vm/build-kit.sh as KIRE_INIT (toolchain not recorded)"
else
    # rustc as vm/init/rust-toolchain.toml selects it.
    INIT_BUILT="built with $(cd "$VM/init" && rustc --version) for $ARCH-unknown-linux-musl"
    log "guest init (cargo, $ARCH-unknown-linux-musl)"
    if [ -n "$CROSS_COMPILE" ]; then
        tv=CARGO_TARGET_$(echo "$ARCH" | tr a-z A-Z)_UNKNOWN_LINUX_MUSL_LINKER
        export "$tv=${!tv:-${CROSS_COMPILE}gcc}"
    fi
    INIT=$(cd "$VM/init" &&
        CARGO_TARGET_DIR="$WORK/cargo" cargo build --release --locked \
            --target "$ARCH-unknown-linux-musl" --message-format=json-render-diagnostics |
        grep -o '"executable":"[^"]*"' | tail -n1 | cut -d'"' -f4)
    [ -n "$INIT" ] || { echo "cargo built no executable in vm/init" >&2; exit 1; }
fi

log "initramfs"
"$VM/mkinitramfs.sh" "$INIT" "$BIN/busybox" "$BIN/mke2fs" "$BIN/initramfs.gz"

# The tarball.
KIT=$WORK/kit
rm -rf "$KIT" && mkdir -p "$KIT"
cp "$BIN/kernel" "$BIN/initramfs.gz" "$KIT/"
echo "$N" >"$KIT/VERSION"
cat >"$KIT/SOURCES" <<EOF
kire VM kit $N for $ARCH

The kernel and the programs in initramfs.gz are free software. Their
complete sources are the tarballs below (SHA-256 given). Copies of exactly
these files are attached to the release this kit comes from,
$REPO_URL/releases/tag/vmkit-$N
next to the kit tarballs. The build scripts and kernel configuration are in
vm/ of $REPO_URL (tag vmkit-$N).

Linux $LINUX_V (GPL-2.0)
  $LINUX_URL
  sha256 $LINUX_SHA
  kernel image: $(basename "$KIMAGE"), configured from ${KARCH} defconfig +
  kernel/configs/kvm_guest.config + vm/kernel/kire.config + vm/kernel/$ARCH.config

BusyBox $BUSYBOX_V (GPL-2.0), /bin/busybox in initramfs.gz
  $BUSYBOX_URL
  sha256 $BUSYBOX_SHA

e2fsprogs $E2FS_V (GPL-2.0), /sbin/mke2fs in initramfs.gz
  $E2FS_URL
  sha256 $E2FS_SHA

musl $MUSL_V (MIT), statically linked into busybox and mke2fs
  $MUSL_URL
  sha256 $MUSL_SHA

/init: kire's guest init, vm/init in $REPO_URL
  (MIT, like kire), $INIT_BUILT;
  statically linked with the Rust standard library, the libc crate and the
  copy of musl (MIT) that Rust's musl target ships.
EOF
TARBALL=$OUT/kire-vmkit-$N-$ARCH.tar.gz
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
    -C "$KIT" -cf - kernel initramfs.gz VERSION SOURCES | gzip -n -9 >"$TARBALL"
(cd "$OUT" && sha256sum "$(basename "$TARBALL")") | tee "$TARBALL.sha256"
ls -l "$KIT" "$TARBALL" >&2
