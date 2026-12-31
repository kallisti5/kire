# Running Linux images in kire: design

How kire runs and builds Linux images, and the interfaces between its parts:
the VM kit, the guest init (`vm/init`) and the host side (`src/vm*.rs`).

## Goal

`kire run alpine:latest echo hi` works on Renku OS (x86_64 first, arm64
later): Linux images are pulled, built, run, exec'd into, stopped, logged and
pushed with the same commands as Haiku images. Haiku images keep running
exactly as today (chroot + team jail); nothing about them changes.

## Approach

Each Linux container runs in its own small Linux virtual machine, started by
kire with QEMU (`qemu-system-x86_64` / `qemu-system-aarch64`, HaikuPorts
qemu 8.2.2, `-accel nvmm` when `/dev/misc/nvmm` works, else `-accel tcg` with
a warning). Like podman on macOS, but one VM per container, no daemon.

Linux layers are **never unpacked on the host**: BFS can't hold device nodes,
Linux xattrs/capabilities or OCI whiteout semantics faithfully. The guest
unpacks them into ext4 itself.

## Pieces

| Piece | Where |
|---|---|
| VM kit: Linux kernel, static busybox, static `mke2fs`, initramfs, CI that builds and releases it | `vm/` (kernel config, build scripts), `.github/workflows/vm.yml` |
| Guest init (PID 1 in the VM): modes, protocol, mounts, network, users, signals, exec | `vm/init/` (Rust, std only + libc, static musl) |
| Host runtime: fetch kit, disks, QEMU command line, stdio relay, lifecycle (create/start/run/supervise/stop/rm/logs/ps/inspect/exec host side), ports, `--network none` | `src/vm.rs`, `src/vmrun.rs`, hooks in `container.rs`, `commands.rs`, `main.rs`, `registry.rs` |
| Volumes (`-v`) for Linux containers, `kire build` with a Linux `FROM` | `src/vmvol.rs`, `src/build.rs`, `src/vmbuild.rs` |
| End-to-end tests (run on Renku OS) | `tests/linux-vm.sh`, `tests/run-on-renku.sh` |

## The VM kit (contract between kit, init, host)

Released as GitHub release assets of the kire repository, tag `vmkit-<N>`
(N an integer, starting at 1), by `.github/workflows/vm.yml`:

    kire-vmkit-<N>-x86_64.tar.gz   kire-vmkit-<N>-aarch64.tar.gz
    (+ .sha256 files, and the exact source tarballs the kits were built from:
    linux, busybox, e2fsprogs, musl)

Each tarball contains:

    kernel          bzImage (x86_64) or Image (aarch64)
    initramfs.gz    newc cpio, gzip: /init (the guest init), /bin/busybox,
                    /sbin/mke2fs, busybox symlinks it needs
    VERSION         the integer N
    SOURCES         versions, upstream URLs and SHA-256 of the sources (Linux,
                    busybox, e2fsprogs, musl), which are also attached to the
                    same release

Built by `vm/build-kit.sh <arch>` (pinned, sha256-checked sources: Linux
6.12.123, busybox 1.38.0, e2fsprogs 1.47.4, all static against musl 1.2.6)
and by `.github/workflows/vm.yml` on a `vmkit-<N>` tag (`vm/VERSION` holds N).
`vm/mkinitramfs.sh INIT BUSYBOX MKE2FS OUT.gz` makes the initramfs alone; it
also holds `/dev/console` (so PID 1 starts with fds 0-2) and empty `/dev`,
`/proc`, `/sys`, `/run`, `/tmp`, `/newroot`, `/etc`. busybox links: `sh`,
`gzip`, `gunzip`, `zcat`, `tar`; any other applet as `/bin/busybox <applet>`.
busybox has no `mke2fs` applet: `/sbin/mke2fs` is e2fsprogs'. There is no
udev: find a virtio-serial port by its `/sys/class/virtio-ports/vportNpM/name`
and open `/dev/vportNpM`. `vm/test-kit.sh` boots a kernel with a test init
and checks the devices and file systems the init relies on.

`src/vm.rs` pins N and the two SHA-256 sums, and downloads the kit from
`VMKIT_URL_BASE/vmkit-<N>/kire-vmkit-<N>-<arch>.tar.gz`. `VMKIT_URL_BASE` is
currently the releases of github.com/idumych/kire, where the kits were
built; upstream kire would publish its own `vmkit-<N>` releases (the
workflow does that on a tag) and change that constant.
`KIRE_VMKIT_URL=<base>` downloads from a mirror instead (the pinned sums are
checked either way). `KIRE_VMKIT=/path/to/dir` (a directory holding `kernel`
and `initramfs.gz`) skips the download, for development. Unpacked kits live
in `<store>/vmkit/<N>-<arch>/`; a lock file next to it lets only one kire
download and install a kit at a time.

Kernel: an LTS kernel (6.12.x), built-in (no modules): virtio-pci,
virtio-mmio, virtio-blk, virtio-net, virtio-console, virtio-rng, ext4 (also
serves ext2), overlayfs, tmpfs, devtmpfs (+automount), devpts, proc, sysfs,
cgroup2, unix sockets, IPv4, IPv6, 9p over virtio (live volumes; in the
kernel since kit 2, mounted by init from kit 3), netfilter not needed, 8250 serial,
x86 ACPI poweroff / arm64 PSCI, `CONFIG_PANIC_TIMEOUT=-1`. Boots in well under
a second under KVM.

## Disks

All disks are virtio-blk, attached in this order, so guest names are fixed:

| Guest | Host file | Mode |
|---|---|---|
| `/dev/vda` | the disk being worked on (see modes) | rw |
| `/dev/vdb` | config block (raw) | ro |
| `/dev/vdc`… | layer blobs (unpack mode) or volume tars (run/build modes; copied volumes only), in the order the config lists them | ro or rw |

Live volumes are not disks: each is a `virtio-9p-pci` device (PCI slots
5-7, eight functions each, so at most 24) exporting a host folder under the
mount tag `kirevolN` (see "Volumes" below).

Host formats: image and container disks are **qcow2** (BFS has no sparse
files; qcow2 grows as needed). Layer blobs are attached as `format=raw`
straight from `<store>/blobs/sha256/<hex>` (gzip or plain tar).
All `-drive` options include `file.locking=off`.

**Config block** (`/dev/vdb`, raw file): bytes 0..8 = ASCII `KIRECFG1`,
bytes 8..12 = little-endian u32 length L, then L bytes of UTF-8 JSON, padded
with zeros to a multiple of 512.

## Modes (config JSON `"mode"`)

### `unpack` — build an image disk

Host creates an empty qcow2 (like `qemu-img create -f qcow2 <f> 64G`; kire
writes the qcow2 header itself, so qemu-img is not needed) as vda, and
attaches the image's layer blobs as vdc… in order.

```json
{"mode":"unpack","layers":[{"dev":"vdc","media_type":"application/vnd.oci.image.layer.v1.tar+gzip"}],"mkfs":true}
```

`"mkfs": false` (incremental unpack for `kire build`): vda is a qcow2 backed by
a previous disk that already holds the ext4; don't run mke2fs, just mount and
apply the layers. `true` always formats; absent formats only a vda without
an ext2/3/4 superblock (details under "Guest init" below). Optional
`"uuid"` (8-4-4-4-12 hex): the new filesystem's UUID and directory hash
seed, so unpacking the same image twice gives the same filesystem metadata.

Init: `mke2fs -t ext4 -q -E lazy_itable_init=1 /dev/vda`, mount it, apply each
layer in order (gunzip if gzip; OCI whiteouts `.wh.<name>` delete, `.wh..wh..opq`
clears the directory; ownership, modes, xattrs, device nodes, hard links kept),
sync, unmount, write the result, power off.

Host keeps the result as `<store>/images/<manifest-hex>/linux.qcow2`,
read-only from then on. Built once per image, reused by all its containers.

### `run` — a container

vda = `<store>/containers/<id>/disk.qcow2`, created with
`qemu-img create -f qcow2 -b <image linux.qcow2> -F qcow2 disk.qcow2`. The
container's changes persist across stop/start and vanish with `rm`.

```json
{"mode":"run",
 "argv":["/bin/sh","-c","echo hi"],
 "env":[["PATH","/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]],
 "cwd":"/",
 "user":"",               // OCI user string: "", "1000", "1000:1000", "nginx", "nginx:www"; init resolves names in the container's /etc/passwd and /etc/group
 "hostname":"3f2a9c1b0d4e",
 "tty":false, "stdin":false, "rows":24, "cols":80,
 "network":"user",        // "user" or "none"
 "dns":["10.0.2.3"],
 "volumes":[{"kind":"9p","tag":"kirevol0","dev":"9p-volume-needs-vm-kit-3","target":"/src","readonly":false},
            {"dev":"vdc","target":"/work","readonly":true}],   // live (9p) or copied (tar disk), see "Volumes"
 "keep_running":false}    // true: init stays up after the command exits only if exec sessions are open (unused in v1)
```

Init: mount vda as `/newroot` (ext4), mount proc, sysfs, devtmpfs,
devpts (`newinstance,ptmxmode=0666`), `/dev/shm` tmpfs, cgroup2 into it; set
hostname; if network is `user`: bring up `lo`, `eth0` 10.0.2.15/24, default
route 10.0.2.2, bind-mount `/etc/resolv.conf` (from `dns`), `/etc/hosts`
and `/etc/hostname`; mount volumes (below); chroot; resolve user; spawn the
command (stdio below);
forward signals; reap; when the command exits: report the exit code, sync,
unmount, power off.

### `build` — one `RUN` step of `kire build`

vda = a fresh qcow2 whose backing file is the current build image disk (so the
step sees the full image). vdc = an empty disk (a qcow2 the host creates,
`layer_max` + 8 bytes) that receives the layer.

```json
{"mode":"build", "...all run keys...", "layer_dev":"vdc", "layer_max":1073741824}
```

Init mounts vda read-only as the lower dir of an overlay (`upper`/`work` on a
fresh ext4 made with mke2fs on a second blank qcow2 `vdd`, see `"scratch_dev"`),
runs the command like `run` mode, then writes the upper dir as an **uncompressed
OCI layer tar** (overlay whiteouts → `.wh.` files, opaque dirs →
`.wh..wh..opq`) to `layer_dev`, preceded by an 8-byte little-endian length.
Host reads it, gzips it, computes digests, and applies it to make the next
build disk (unpack mode, incremental: vda backing = previous disk, one layer).

### Volumes (`-v`)

A Linux container runs in its own VM, so a host folder can't be bind
mounted. kire picks one of two ways at every start (`vm::volume_sharing`):

**Live (9p)**, when QEMU can export a folder (its `-machine none -device
help` lists `virtio-9p-pci`; about 20 ms, run at each start) and the kit
can mount it (kit 3 or later, or a `KIRE_VMKIT` directory).
`KIRE_VM_9P=0` (or `false`, `no`, `off`) turns it off (tests use it for
the fallback). At most 24 volumes per container (checked at create). Every volume,
`:ro` or not, is the host folder itself:

    -fsdev local,id=fsN,path=<canonical host dir>,security_model=none,multidevs=remap[,readonly=on]
    -device virtio-9p-pci,fsdev=fsN,mount_tag=kirevolN,addr=0x05.N…

and init mounts it at the target with `-t 9p -o
trans=virtio,version=9p2000.L,msize=512000,cache=mmap,access=client`
(plus `MS_RDONLY` for `:ro`). Changes go straight to the host folder; host
edits show up in the running container; two containers sharing a folder
see each other's writes, like Docker bind mounts.

- `security_model=none`: QEMU creates files as the user running it (kire's
  user), with the modes the guest asks for, so a file the container writes
  is an ordinary file of the invoking user with its real mode. Changing
  ownership (`chown`) needs that user to be allowed to, so on Linux hosts
  (QEMU unprivileged) `chown` to another owner fails with EPERM (GNU tar
  as root: use `--no-same-owner`; busybox tar ignores it); on Renku, where
  everything runs as uid 0, it should work (untested: Renku's QEMU has no
  9p yet). The container sees the host's owners
  and modes. `mapped-xattr`/`mapped-file` would fake ownership in
  `user.virtfs.*` xattrs or hidden `.virtfs_metadata` folders and create
  every host file 0600/0700 (the real mode only in the metadata), so
  scripts the container makes would not be executable on the host.
  `passthrough` needs QEMU to run as root.
- `access=client`: the guest kernel checks permissions against those modes
  and owners (a non-root container user can't write into a folder it
  doesn't own, as with Docker); with the default `access=user` QEMU would
  allow anything the host user may do.
- `cache=mmap`: read-ahead and write-back page cache, no metadata cache, so
  attributes are fetched on every lookup and host edits are seen at the
  next open (measured: a host rewrite shows on the next `cat`; `cache=loose`
  never showed it). Writes reach the host
  when the file is closed or flushed, or within seconds by write-back; on a
  normal exit init syncs before powering off. `kire stop` (and `rm -f`)
  past its timeout first has init SIGKILL the command, so init still
  syncs and powers off; only if the VM isn't gone 3 s later is QEMU
  killed, and then (or if QEMU or the host dies) data not yet written back
  is lost.
  `cache=none` had the same metadata cost and 5-10 times slower big-file
  I/O.
- `msize=512000`: the largest message the 6.12 virtio transport takes (it
  clamps bigger values to it); 128 KiB read a 512 MiB file about a third
  slower.
- `multidevs=remap`: a folder spanning several host filesystems gets
  distinct inode numbers instead of colliding ones.

Symlinks are resolved in the guest (a symlink to `/` or `../..` in a volume
points into the container, not the host), and QEMU's local backend opens
every path component below the shared folder without following symlinks,
so the guest can't reach outside it; `readonly=on` makes QEMU refuse every
write to a `:ro` volume. kire's store is never shared: a volume inside it is
refused, and a volume containing it (`-v ~:/root`) is refused read-write
(the container could rewrite kire's images and containers); read-only it
is copied like a volume without 9p, with the store left out (shared live,
the container could read other containers' disks and settings), while the
container's other volumes stay live.

With `security_model=none` a symlink the guest makes is a real host
symlink. Volume sources are stored canonical at create, and each start
refuses a source that no longer resolves to itself ("now resolves to …"):
otherwise, with `-v ~/proj:/src -v ~/proj/out:/out`, the container could
replace `/src/out` with a symlink to `~/.ssh` and have the next start
export that read-write. Within one VM this check is enough, so nested
volumes are allowed: QEMU opens every export's folder when it starts,
before the guest runs, and stays below that open folder. **Known gap:**
another *running* container with a read-write share of a parent folder can
swap a component between kire's check and QEMU's open of the folder (a
window of well under a second at start).

Cost (x86_64 KVM, host folder on tmpfs, 1 GiB guest): a 512 MiB file is
written in ~0.3-0.6 s and read in ~0.3 s, as on the container's ext4. Small
files are bound by QEMU's per-request latency (~0.1-0.3 ms): untarring 5,000
1 KiB files takes ~11 s (ext4: 0.08 s), and reading them back ~2 s (0.2 s).
A compile (Lua 5.4, `make -j2`) takes 3.2 s in a volume, 3.05 s on ext4.
Starting a container with a volume costs no measurable time.

**Copy (no 9p)**: read-only volumes only. A `-v` without `:ro` is refused at
create and run time ("read-write volume -v HOST:PATH needs a QEMU with 9p
(virtfs) support and VM kit 3 or later: <why>; -v HOST:PATH:ro gives the
container a read-only copy"). Merging a container's changes back into a
host folder kept producing bugs (lost host edits and attributes, writes
outside the folder, races between containers, a hostile guest filling the
host disk), so without 9p kire never writes to a volume's host folder.

Each copied volume is a raw disk holding the host folder as a plain tar,
attached read-only (`vdc`… after any other disks, in `-v` order). No
padding: BFS has no sparse files, and a tar is a whole number of 512-byte
blocks. kire's own store is never packed: a volume inside it is refused, a
volume containing it (`-v ~:/root:ro`) leaves it out. Each file is packed at
the size it had when stat'ed, so a file growing while it is read can't grow
the disk. The disks are deleted after the run.

A kit older than 3 doesn't know `"kind":"9p"`: it would open
`/dev/<dev>`, so 9p entries carry `"dev":"9p-volume-needs-vm-kit-3"` and such
a kit fails with "volume /src: /dev/9p-volume-needs-vm-kit-3: No such file or
directory" instead of mounting something else. kire itself only shares live
with a pinned kit of version 3 or later.

### `kire build` on the host (`src/build.rs`, `src/vmbuild.rs`)

- COPY/ADD never need a VM: the layer tar is made from the build context.
  Docker's destination rules (existing directory without a trailing `/`,
  symlinked parents such as `/bin -> usr/bin`, parents keeping the image's
  mode/owner, `--chown` names from the image's /etc/passwd and /etc/group)
  are resolved against an index of the image built from the layer tars'
  headers (whiteouts applied); no layer is unpacked.
- RUN: the build disk (base `linux.qcow2`, then incremental unpack-mode
  disks, one per run of new layers) gets a fresh qcow2 on top as vda;
  vdc = output qcow2 of `KIRE_BUILD_LAYER_MAX` (default 1 GiB, at most
  64 GiB) + 8 bytes, which takes only the space the layer does (BFS has no
  sparse files, so a raw file would be written out in full); kire reads it
  back itself; vdd = blank qcow2 scratch.
- COPY/ADD options: `--chown` and `--chmod` (octal; also applied to copied
  directories), ARG/ENV-expanded. Any other option (`--from`, `--link`, …)
  is an error rather than being ignored. A step whose layer has no entries is recorded
  as an empty-layer history entry.
- ADD does not fetch URLs or unpack local archives (same as for Haiku).

## Channels (virtio-serial)

One `virtio-serial-pci` (`-device virtio-serial-device` on aarch64 virt with
mmio, or pci there too) with named ports. Each port is a QEMU
`-chardev socket,path=<sock>` (client mode: kire listens on the socket before
starting QEMU, and QEMU connects while it starts, so no guest output can be
lost before kire is attached). Sockets live in `<store>/run/<id>/` (paths
stay short, under 100 bytes), next to `api.sock`, where the container's
supervisor (the foreground `kire run`, or `kire __supervise`) serves
`kire exec` and `kire stop`: one line-JSON client per connection sends
`{"t":"exec",…}` (without "id"; the supervisor assigns one and strips it from
the replies) then exec_stdin/exec_stdin_eof/exec_signal, or a single
`{"t":"signal","sig":N}`.

| Port name | Direction | Content |
|---|---|---|
| `kire.ctl` | both | line-delimited JSON messages, below |
| `kire.stdout` | guest→host | the command's stdout bytes (or the pty when `tty`) |
| `kire.stderr` | guest→host | the command's stderr (unused when `tty`) |
| `kire.stdin` | host→guest | stdin bytes; EOF is sent as a ctl message (sockets can't half-close through virtio-serial reliably) |

Kernel console: `console=hvc0` on a separate `virtconsole` port routed to
`<store>/containers/<id>/logs/vm.log` (debug), plus `KIRE_VM_DEBUG=1` adds a
serial console to stderr.

**ctl messages** (one JSON object per line):

guest→host:

    {"t":"ready"}                         init is up, before starting the command
    {"t":"started","pid":123}
    {"t":"exit","code":0}                 the command ended; code = exit status, or 128+signal
    {"t":"error","msg":"..."}             init could not start the command (host reports exit 127 for "not found", 126 otherwise, kind given in "kind":"notfound"|"other")
    {"t":"exec_started","id":"e1","pid":130}
    {"t":"exec_exit","id":"e1","code":0}
    {"t":"done"}                          unpack/build finished successfully
    {"t":"log","msg":"..."}               init diagnostics → vm.log

host→guest:

    {"t":"stdin_eof"}
    {"t":"signal","sig":15}               to the command's process group
    {"t":"resize","rows":40,"cols":120}
    {"t":"exec","id":"e1","argv":[...],"env":[...],"cwd":"/","user":"","tty":false}
    {"t":"exec_stdin","id":"e1","data":"<base64>"}  / {"t":"exec_stdin_eof","id":"e1"}
    {"t":"exec_signal","id":"e1","sig":15}

Exec output comes back as `{"t":"exec_out","id":"e1","fd":1|2,"data":"<base64>"}`
on ctl (exec is low-volume; the main command gets the dedicated ports).

Exit: after `exit`, init syncs, unmounts, and powers off (`reboot(RB_POWER_OFF)`);
QEMU runs with `-no-reboot` and exits. The host takes the exit code from
the `exit` message; if QEMU dies without one, exit code 125 and the error
"VM exited without a result" (with the tail of vm.log in the supervisor log).

## Host QEMU command (x86_64)

    qemu-system-x86_64 -nodefaults -no-user-config -display none -no-reboot
      -serial none -monitor none (KIRE_VM_DEBUG=1: -serial stdio, console=ttyS0)
      -accel nvmm|tcg|kvm -cpu max (host under kvm, for development on Linux)
      -M q35 (try microvm later) -m 512M (option --memory) -smp 2 (--cpus)
      -kernel kernel -initrd initramfs.gz
      -append "console=hvc0 quiet panic=-1 rdinit=/init"
      -drive if=none,id=vda,file=disk.qcow2,format=qcow2,file.locking=off -device virtio-blk-pci,drive=vda,addr=0x08.0,multifunction=on
      -drive if=none,id=vdb,file=config.raw,format=raw,readonly=on,file.locking=off -device virtio-blk-pci,drive=vdb,addr=0x08.1
      ... vdc… (disk n at slot 0x08+n/8, function n%8: probed, and named, in order)
      -device virtio-serial-pci,addr=0x02
      -chardev socket,id=ch_ctl,path=…/ctl.sock  -device virtserialport,chardev=ch_ctl,name=kire.ctl
      (same for stdout, stderr, stdin)
      -chardev file,id=con,path=…/vm.log,append=on -device virtconsole,chardev=con
      -netdev user,id=n0[,hostfwd=tcp::HOST-:CONT…] -device virtio-net-pci,netdev=n0,addr=0x03   (absent for --network none)
      -device virtio-rng-pci,addr=0x04

aarch64: `qemu-system-aarch64 -M virt -cpu max -accel tcg` (no NVMM on arm64),
same devices.

The QEMU process is the container's "pid" in `state.json` (so `ps`,
`is_alive` and `stop`'s kill fallback keep working); state gains
`"runtime":"linux-vm"`. `stop` sends `signal 15` over ctl (through
`api.sock`), waits the timeout, then kills QEMU. `stop` then waits, without
a time limit, until the supervisor has saved the final state, so a `stop`
followed by `start` or `rm` never races it.

**Locks** (advisory `flock`s, released when the holder exits, so a killed
kire leaves none behind):

- `<container>/run.lock`: held by the process that runs a Linux container
  (foreground `kire run`/`start`, or the supervisor, which inherits it from
  `kire start -d`) until it has saved the final state. `start` refuses while it is held; `rm` refuses too (`rm -f`
  stops the container and waits for it). Haiku containers have no run lock.
- `<store>/images/<hex>/linux.qcow2.lock`: held while the image disk is
  made, so two kire processes never both make it; the second waits and
  reuses the first one's disk. The disk is never replaced once made.
- `<store>/images/<hex>/linux.qcow2.users`: held shared by every kire
  process using the image disk, exclusively by `kire vm prune` while it
  deletes one, so prune skips disks in use (including by builds).
- `<store>/tmp/<unpack|build…>/in-use.lock`: held by an unpack or build VM's
  work directory; prune deletes only unlocked ones (and unlocked
  `linux.qcow2.tmp-*` leftovers of interrupted unpacks).

The container's
`config.json` keeps the OCI-style `process` section (args, env, cwd,
`user.username`) plus a `"kire.vm"` object: memory_mb, cpus, network, ports,
tty, interactive, user, hostname. Logs: `logs/vm.log` (guest console and
init `log` messages), `logs/qemu.log` (QEMU's own output), `logs/stdio.log`
(the command's output when detached).

## CLI changes

- `run`/`create` accept Linux images; new options `--memory`/`-m`, `--cpus`,
  `-p [IP:]HOST:CONTAINER[/tcp|udp]`, `--network user|none` (Linux only; error
  on Haiku images), and `-i`/`-t` (also on `exec`; accepted and ignored for
  Haiku images, whose foreground runs already inherit the terminal).
  `run -d -i` keeps the command's stdin open (never EOF), like `docker run -di`.
- `kire info` shows the VM kit version, accelerator (nvmm/tcg) and QEMU path.
- `kire vm fetch` downloads and verifies the kit; `kire vm prune` deletes
  cached image disks.
- The pull warning "can't run on Haiku" goes away for `linux/amd64` (and
  `linux/arm64` on arm64 hosts); other platforms still warn.
- Default platform when pulling a multi-arch image stays haiku first, then
  linux/<host arch>.

## Limits (documented, not bugs)

- A running container with a read-write volume can, in the instant
  another container starts, swap a sub-folder that the other container
  shares for a symlink elsewhere (see "Volumes"); sharing a folder
  read-write gives the container that much power over its sub-folders.
- `-v` is live only where QEMU has 9p (virtfs): today's Renku QEMU has
  not, so there volumes are read-only copies packed at start, and
  read-write volumes are refused. In live volumes, `chown` to another owner
  fails on Linux hosts, small-file work is slow (~2 ms a file to create),
  and data not yet written back is lost if the VM is killed.
- One VM per container: about 1 s to start with NVMM, much slower under TCG.
- No GPU, no `--privileged`, no host networking; UDP port publishing only if
  QEMU's slirp supports it (`hostfwd=udp:`).

## Conventions

- Match kire's style: anyhow, small free functions, no new crates. The
  guest init uses std + libc only.

## Guest init: what it implements (vm/init)

Clarifications of the contracts above, as implemented and tested by
`vm/init/test/run-vm.sh` (QEMU + KVM, alpine:3.20). Host code must follow
these.

**Ports and connection.** Guest reads on a virtio port return 0 while the
host side is not connected, and guest writes block until it is. So the
host must connect to all four sockets (`ctl`, `stdout`, `stderr`, `stdin`),
even in tty mode or without `-i`, and keep reading `stdout`/`stderr`, or
the command blocks on output. Init writes all of the command's output to
the ports **before** it sends `exit`; the host should keep draining
`stdout`/`stderr` until QEMU has exited, then use the `exit` code.

**ready** is sent in every mode, right after the config block was read;
all four ports are open by then. Host→guest bytes written before the guest
opened its port are held by QEMU as long as the host keeps its socket open,
and discarded if the host closes it first; kire writes to ctl and
`kire.stdin` only after `ready` anyway. In `unpack` mode the host gets
`ready`, then `done` (or `error`).

**unpack.** Optional `"mkfs"`: `true` always formats vda, `false` never
does (a vda without an ext4 filesystem is then an error); absent, vda gets
`mke2fs` only when it has no ext2/3/4 superblock. So "incremental unpack"
is: new qcow2 backed by the previous disk as vda (`"mkfs": false`), the
one new layer as vdc. Compression is detected from the blob's first bytes
(gzip, or plain tar); zstd is refused with an error, and so is any gzip
error (bad CRC or length), even when the tar inside ended cleanly. Whiteouts follow the
OCI spec (they never remove entries of the same layer; opaque dirs keep what
the same layer adds, before or after the marker). Kept: owner, mode incl.
setuid, mtime, xattrs (`SCHILY.xattr.*`), char/block devices, fifos, hard
links, symlinks; GNU long names and pax long paths. Layers are applied
inside a chroot of the new root, so absolute symlinks resolve in the image.

**run.** `/dev` is a tmpfs with null, zero, full, random, urandom, tty,
ptmx→pts/ptmx, fd/stdin/stdout/stderr links, `pts` (devpts newinstance) and
`shm`, not a devtmpfs (that would show the VM's disks). `/proc`, `/sys`
(read-only), cgroup2 at `/sys/fs/cgroup`. `/etc/hosts`, `/etc/hostname`,
`/etc/resolv.conf` are bind-mounted from files in init's own tmpfs (the
image's files are not changed; an absent file gets an empty stub; a
symlink there is followed inside the container root and the mount goes on
its target, created empty if missing, as runc does). Mount points and the
missing `cwd` are looked up inside the container root too: symlinks in the
path (Debian's `/var/run -> /run`) resolve as the container sees them,
never to init's own directories. `"dns": []` with network `user`
→ `nameserver 10.0.2.3`. Env: PATH, HOSTNAME, HOME (from passwd) and, with
tty, TERM=xterm are added when missing. A missing `cwd` is created (every missing component) owned by the
resolved uid:gid, as BuildKit does for WORKDIR, in run and build mode. User
strings resolve like runc: unknown names are an error (kind `other`),
unknown numeric uids run with gid 0. The command runs as a session leader
(`setsid`); `signal` goes to its process group (falls back to the pid).
When it exits, everything else in the VM is killed (SIGKILL), output is
flushed, then `exit` is sent. `exit` code is
the status, or 128+signal. `"stdin": true` gives the command a pipe (or the
pty) fed from `kire.stdin`. `{"t":"stdin_eof","bytes":N}`: init forwards
exactly N bytes (counted from the start) and then closes the pipe (tty:
sends ^D); if fewer have arrived and the port stays silent for 2 s, it logs
"stdin: X of N bytes arrived" and closes anyway. Without `bytes`, it drains
the port until it has been quiet for 100 ms. The host must keep its end of
the stdin socket open until QEMU exits: when the socket closes, QEMU drops
whatever it has not passed to the guest yet.
A command that can't be started gives `{"t":"error","kind":"notfound"}`
(not found in PATH) or `"other"`, after `ready`.

**exec** (ctl message) optional keys: `env` absent → the container's env;
`user` absent → the container's user; `cwd` "" → the container's cwd;
`"stdin"` (default **true**: a pipe that stays open until
`exec_stdin_eof`; send `"stdin":false` for /dev/null, i.e. no `-i`);
`tty` (pty; output comes as `fd` 1). `exec_signal` goes to the exec's
process group. If the exec cannot start, there is no `exec_started`, only
`{"t":"exec_exit","id":…,"code":127|126,"kind":"notfound"|"other","error":"…"}`.
`exec_exit` comes after the last `exec_out` of that id. Execs still running
when the main command exits are killed without an `exec_exit`.

**build.** Disks: vda = image disk (mounted read-only as the overlay's
lower dir), `layer_dev` (default `vdc`), `scratch_dev` (default `vdd`,
blank; init runs mke2fs on it), volumes after those. If the command exits
0, the upper dir is written to `layer_dev` as: u64 LE length N, then N bytes
of uncompressed tar (entries relative, dirs end in `/`, no `./` entry;
whiteouts as empty `.wh.<name>` files, opaque dirs as `<dir>/.wh..wh..opq`;
overlay's own `trusted.overlay.*` xattrs dropped; the mount points and stub
files init created, if still empty, are left out, and so are dirs that are
in upper only because of copy-up: same mode and owner as in lower, not
opaque, nothing packed below them. A `RUN true` gives an empty tar. Then `exit` (code 0) and
`done`. A nonzero exit: `exit` only, no layer. If the layer does not fit in
`layer_max` or on the disk: `error` (kind `other`), no `exit`. The layer is
written data first, sync, then the length at byte 0, sync, so a VM killed
half way never leaves a valid length over stale data.

**Volumes**, by `volumes[].kind`. `"9p"` (kit 3+): mount the 9p export
`tag` at `target` with the options under "Volumes" above, read-only if
`readonly`. Absent (or `"tar"`): `vdN` from `volumes[].dev` holds a plain
tar at byte 0 (zero padding after it is fine), extracted into a tmpfs
mounted at `target` (volumes live in guest RAM: keep them well under
`--memory`), then remounted read-only, whatever `readonly` says; nothing is
written back. Any other kind is an error.

**Errors** anywhere (bad config, mount failure, panic) → `{"t":"error",
"kind":"other","msg":…}`, then power off. Init's own diagnostics go to the
console (vm.log); important ones also as `{"t":"log"}`.
