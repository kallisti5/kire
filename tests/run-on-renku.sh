#!/bin/sh
# Build a git ref of kire inside a Renku OS VM and run tests/linux-vm.sh there.
#
#   tests/run-on-renku.sh [REF]          (default REF: HEAD)
#
# Environment:
#   VM        ssh host alias of the Renku VM (required)
#   KIT       local directory with kernel + initramfs.gz to use as KIRE_VMKIT
#             (copied into the VM); unset: kire's own kit (released or cached)
#   ACCEL     KIRE_VM_ACCEL for the run (nvmm|tcg; default: kire decides)
#   T_ONLY    passed to linux-vm.sh (run only checks with these name prefixes)
#   FRESH=1   start with an empty test store (default: keep pulled images)
#
# The tree goes to /boot/home/src/kire-test-run in the VM, the test store is
# /boot/home/kire-test-root. Exit status: that of linux-vm.sh.
set -eu
REF=${1:-HEAD}
VM=${VM:?set VM to the ssh host alias of a Renku VM}
HERE=$(cd "$(dirname "$0")/.." && pwd)
DEST=/boot/home/src/kire-test-run
REV=$(git -C "$HERE" rev-parse --short "$REF")

echo "== $REF ($REV) -> $VM:$DEST"
git -C "$HERE" archive --prefix=t/ "$REF" | ssh "$VM" "mkdir -p $DEST && cd $DEST && rm -rf t.new && mkdir t.new && tar xmf - -C t.new && find . -mindepth 1 -maxdepth 1 ! -name target ! -name t.new -exec rm -rf {} + && mv t.new/t/* t.new/t/.[!.]* . 2>/dev/null; rm -rf t.new"

# The checks themselves always come from this working tree, so any ref
# (one without tests/, or a merge of other branches) can be tested.
ssh "$VM" "mkdir -p $DEST/tests"; scp -q "$HERE/tests/linux-vm.sh" "$VM:$DEST/tests/linux-vm.sh"

ENV="KIRE=$DEST/target/release/kire KIRE_ROOT=/boot/home/kire-test-root"
if [ -n "${KIT:-}" ]; then
	ssh "$VM" "rm -rf /boot/home/vmkit-test && mkdir -p /boot/home/vmkit-test"
	scp -q "$KIT/kernel" "$KIT/initramfs.gz" "$VM:/boot/home/vmkit-test/"
	ENV="$ENV KIRE_VMKIT=/boot/home/vmkit-test"
fi
[ -n "${ACCEL:-}" ] && ENV="$ENV KIRE_VM_ACCEL=$ACCEL"
[ -n "${T_ONLY:-}" ] && ENV="$ENV T_ONLY='$T_ONLY'"
[ "${FRESH:-0}" = 1 ] && ssh "$VM" "rm -rf /boot/home/kire-test-root"

echo "== cargo build --release"
ssh "$VM" "cd $DEST && cargo build --release 2>&1 | tail -n 3"

echo "== tests/linux-vm.sh"
rc=0
ssh "$VM" "cd $DEST && env $ENV sh tests/linux-vm.sh" || rc=$?
if [ -z "${T_ONLY:-}" ]; then
	echo "== tests/linux-vm.sh --tty (ssh -tt)"
	ssh -tt "$VM" "cd $DEST && env $ENV sh tests/linux-vm.sh --tty" | tr -d '\r' || rc=1
fi
exit $rc
