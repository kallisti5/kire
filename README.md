# kire

![logo](docs/kire.svg)

A small Rust-based podman/docker-like container engine for *iku compatible operating systems such as [RenkuOS](https://renkuos.org), [R5 OS](https://r5-operating-system.github.io), and [Haiku](https://haiku-os.org).

<img src="docs/iku-compatible.svg" height="32" alt="*iku Compatible">

`kire` runs native *iku software in a chroot, borrowing the OCI image
format for packaging, transport, and a familiar CLI. It is deliberately
daemonless, like podman.

```
$ kire bootstrap
$ kire run --rm haiku:latest /boot/system/bin/bash -c 'echo hello from Haiku'
hello from Haiku

$ kire pull alpine:latest
$ kire images
REPOSITORY:TAG       IMAGE ID       PLATFORM       SIZE       CREATED
alpine:latest        9a02d613f3a6   linux/amd64    3.7 MiB    ...
haiku:latest         b51634a2ded4   haiku/amd64    92.8 MiB   ...
```

Haiku images run as **Haiku binaries**, with Haiku's native `chroot()` as the
isolation primitive. Linux images run too, each in its own small Linux VM:
see the next section.

## Linux images

kire also **runs Linux images**, not just stores them. The same commands
work for both kinds:

```
$ kire run --rm alpine:3.20 echo hello from Linux
hello from Linux
$ kire run -d --name web -p 8080:80 busybox:1.36 httpd -f -p 80
$ kire exec web ls /
$ kire build -t myapp .        # FROM alpine, RUN apk add …, COPY …
```

**How it works.** Renku has no Linux compatibility layer, so kire does what
podman does on macOS: every Linux container gets its own small virtual
machine, started with QEMU.

- **A VM kit** (`vm/`): a Linux 6.12 LTS kernel with everything built in, and
  a tiny initramfs holding kire's guest init, a static busybox and `mke2fs`.
  GitHub Actions builds it for x86_64 and aarch64 from pinned, checksummed
  sources and publishes it as a release (`vmkit-N`); `kire vm fetch`
  downloads and verifies it.
- **The guest init** (`vm/init/`, Rust, static musl): PID 1 inside the VM. It
  reads a small config disk, mounts the container's disk, sets up `/dev`,
  the network, the hostname and the user, runs the command, relays its
  stdin/stdout/stderr, forwards signals, runs `kire exec` sessions, reports
  the exit code and powers the VM off.
- **Layers are unpacked inside Linux, not on BFS.** BFS can't hold Linux
  device nodes, ownership and xattrs faithfully, so the first run of an image
  boots the VM in "unpack" mode, which applies the OCI layers (whiteouts
  included) to an ext4 disk. That disk is kept as a qcow2 file and shared
  read-only by all containers of the image; each container writes to its own
  qcow2 overlay, so its changes survive `stop`/`start`.
- **The host side** (`src/vm.rs`, `src/vmrun.rs`): kire builds the QEMU
  command line, talks to the guest over virtio-serial ports (a JSON control
  channel plus stdin, stdout and stderr), and keeps the usual container
  lifecycle: `run`, `-it`, `-d`, `logs`, `ps`, `exec`, `stop`, `start`, `rm`.
  New options for Linux images: `-p HOST:CONTAINER`, `--network user|none`,
  `--memory`, `--cpus`.
- **Volumes** (`src/vmvol.rs`): where QEMU has 9p (virtfs) support,
  `-v HOST:CONTAINER[:ro]` shares the host folder live, read-write or
  read-only: files the container writes are ordinary files of your user,
  and host edits show up in the running container. Renku's packaged QEMU
  doesn't have it yet; a patch that adds it is proposed in
  RenkuOS/RenkuOSPorts#104.
  Without 9p only `-v HOST:CONTAINER:ro` works: the folder is copied into
  the VM at start and mounted read-only, and a `-v` without `:ro` is
  refused. kire picks at each start; `KIRE_VM_9P=0` (or `off`) forces the
  copy. kire's store is never shared or copied into a volume (a read-write
  volume containing it is refused; a read-only one is always copied,
  without the store).
- **Builds** (`src/vmbuild.rs`): `kire build` with a Linux `FROM` makes
  `COPY`/`ADD` layers on the host and runs each `RUN` step in a VM over an
  overlay; the changes come back as an OCI layer. The result is a normal
  linux image you can `run`, `save` and `push`. `COPY`/`ADD` take `--chown`
  and `--chmod`; other options such as `--from` are refused.

**Needs:** QEMU from HaikuPorts (`pkgman install qemu`); kire writes its
qcow2 disks itself, so `qemu-img` is not used.
kire uses **NVMM** acceleration on Renku kernels hrev60072+4328 or newer
(older ones crash when an NVMM guest exits; fixed by RenkuOS/Source#1684),
and falls back to QEMU's slower software emulation (TCG) otherwise.
`KIRE_VM_ACCEL=nvmm|tcg` overrides. `kire info` shows what it picked.

**The VM kit** is downloaded on first use (or with `kire vm fetch`) from the
`vmkit-N` release pinned in `src/vm.rs` (`VMKIT_URL_BASE`, currently the
releases of github.com/idumych/kire, where it was built; upstream kire
would publish its own `vmkit-N` and change that constant), and checked
against pinned SHA-256 sums. `KIRE_VMKIT_URL=<base URL>` downloads from a
mirror instead; `KIRE_VMKIT=<dir>` uses a local `kernel` + `initramfs.gz`.

**Status:** work in progress. Tested end to end on Renku x86_64
(hrev60072+4685, in a VM; `tests/linux-vm.sh`, all 85 checks under NVMM
with live 9p volumes using that patched QEMU, and earlier under TCG) and on a Linux
host under KVM. Not yet tested: Renku on real
hardware, aarch64, and `kire push` of a Linux image. The full design is in
[docs/linux-vm-design.md](docs/linux-vm-design.md).

## Features

* `bootstrap` — build a Haiku base image by extracting `.hpkg` files from the
  host's `/boot/system/packages` and resolving missing shared libraries.
* `run`, `create`, `start`, `stop`, `restart`, `rm`, `ps`, `exec`, `logs`,
  `inspect` — podman-style container lifecycle.
* `pull`, `push` — OCI Distribution / Docker Registry v2, Bearer token and
  Basic auth, manifest lists and platform selection.
* `login`, `logout` — store registry credentials and use them automatically for
  `pull`, `push`, and build-time base-image pulls.
* `build` — Dockerfile/Containerfile syntax with `FROM`, `RUN`, `COPY`, `ADD`,
  `ENV`, `ARG`, `WORKDIR`, `USER`, `CMD`, `ENTRYPOINT`, `SHELL`, `LABEL`,
  `EXPOSE`, and `VOLUME`.
* `import`, `export`, `save`, `load` — rootfs tars and OCI image-layout tars
  (`export` is for Haiku images only).
* OCI layer handling: gzip/plain tar, whiteouts, opaque directories, hardlink
  fallback (BFS has no hard links), and safe symlink resolution below the
  rootfs.
* Per-container writable rootfs, detached supervisor process, exit-code and
  log capture.
* `-v HOST:CONTAINER[:ro]` bind mounts via Haiku's `bindfs`.
* Native `/dev` provided by a read-only `bindfs` mount of the host's `/dev`.
  When the installed bindfs supports `include`/`exclude`, `/dev` is filtered
  to a safe set of device nodes; otherwise kire falls back to the full mount.
* Team jails used automatically when the host kernel provides
  `enter_team_jail()`. A container team only sees and signals teams in its own
  jail and cannot perform host-wide operations. Detection is dynamic, so kire
  still runs on hosts without team-jail support.

## Requirements

* Haiku or compatible *iku distro
* Rust and Cargo (HaikuPorts `rust_bin`).
* `package` (part of Haiku), `curl`, `mount`/`unmount`, and the `bindfs` kernel
  file-system add-on (all standard on current Haiku).
* Root privileges. Haiku's default user is uid 0; `chroot()` requires it.

## Build

```sh
cargo build --release
./target/release/kire --help
```

Install it somewhere in `PATH`:

```sh
cp target/release/kire /boot/system/non-packaged/bin/
```

> Haiku's rustc 1.94 can ICE with LTO on this crate graph, so the release
> profile disables LTO.

## Quick start

Build a base image from the running Haiku installation:

```sh
kire bootstrap
```

This extracts a curated set of packages (`haiku`, `bash`, `coreutils`,
`curl`, `openssl`, `tar`, ...) into an image tagged `haiku:latest`, then
scans ELF binaries and copies any still-missing shared libraries from the
host. The image is roughly 240 MiB uncompressed / 90 MiB compressed.

Run a shell or a command:

```sh
kire run --rm haiku:latest /boot/system/bin/bash
kire run --rm haiku:latest /boot/system/bin/bash -c 'uname -a; ls /'
```

Detached containers, logs, and exec:

```sh
kire run -d --name sleeper haiku:latest \
  /boot/system/bin/bash -c 'for i in 1 2 3; do echo tick $i; sleep 1; done'
kire ps
kire logs -f sleeper
kire exec sleeper /boot/system/bin/bash -c 'echo inside'
kire stop sleeper
kire rm sleeper
```

Bind mounts:

```sh
kire run --rm -v /boot/home/project:/work:ro haiku:latest \
  /boot/system/bin/bash -c 'cat /work/README.md'
```

Build an image:

```sh
cat > Dockerfile <<'EOF'
FROM haiku:latest
WORKDIR /boot/home
COPY app /boot/home/app
RUN echo built-on-haiku > /boot/home/stamp
CMD ["/boot/home/app"]
EOF

kire build -t example/app:1 .
kire run --rm example/app:1
```

`kire build` searches for `Containerfile` first and falls back to `Dockerfile`,
matching podman/buildah. Use `-f PATH` to select another file explicitly.

OCI transport:

```sh
kire pull alpine:latest
kire save -o alpine-oci.tar alpine:latest
kire load -i alpine-oci.tar -t alpine:copy
kire export haiku:latest haiku-rootfs.tar
kire import haiku-rootfs.tar haiku:imported
```

## Registry login

`kire` stores credentials for remote registries and reuses them automatically.

```sh
kire login docker.io
kire login -u myuser --password-stdin ghcr.io
kire login --get-login ghcr.io
kire logout ghcr.io
```

`kire login REGISTRY` prompts for a username and a hidden password. Use
`--password-stdin` for CI pipelines (with `-u` when there is no terminal).
Credentials are validated against the registry before being saved.

The auth file defaults to `$HOME/.config/kire/auth.json`; override it with
`KIRE_AUTHFILE`. It uses the Docker-compatible `auths` format with a base64
`auth` field and is written with mode `0600`:

```json
{
  "auths": {
    "docker.io": {
      "auth": "dXNlcjpwYXNzd29yZA=="
    }
  }
}
```

Base64 is encoding, not encryption. Protect the file as you would a password
file. `pull`, `push`, and `build` use stored credentials by default;
`--username`/`--password` override them for a single command.

## How it works

### Root filesystem from Haiku packages

Haiku's `/boot/system` is a read-only `packagefs` view assembled from `.hpkg`
files. Copying all of it is unnecessary and huge. `kire bootstrap`
instead uses Haiku's `package extract` to unpack the selected packages into a
normal BFS directory:

```
<store>/tmp/bootstrap-.../boot/system/...
```

It then adds the usual root-level symlinks (`/bin`, `/lib`, `/etc`, `/system`,
`/tmp`, `/var`, `/packages`, `/home`, `/Haiku`) and scans every ELF object in
the tree for `DT_NEEDED` entries. Missing libraries are copied from the host
and rescanned transitively. This makes the extracted base self-contained
without depending on packagefs at runtime.

### Containers

A container is a directory under the store:

```
~/.local/share/kire/containers/<id>/
  config.json      # OCI runtime-spec-like config
  state.json       # id, name, image, pid, status, mounts, exit code
  rootfs/          # writable copy of the image rootfs
  logs/
    stdio.log      # detached stdout/stderr
    supervisor.log
```

`run`/`create` copies the image rootfs. `start` mounts `/dev` read-only with
`bindfs` (BFS cannot create device nodes), applies user bind mounts, and spawns
the process. For detached containers a small supervisor process (`kire
__supervise`) stays as the parent, captures the exit code, updates state,
unmounts, and optionally removes the container (`--rm`).

When bindfs supports the `include`/`exclude` mount parameters, kire mounts a
filtered `/dev` that exposes only safe devices (`null`, `zero`, `random`,
`tty`, PTYs, ...) and hides host disks, graphics, input, USB, and similar
device classes. Availability is detected with a short mount probe and shown by
`kire info` as `bindfs /dev (filtered)` or `bindfs /dev (unfiltered)`. The
behavior can be tuned with:

* `KIRE_DEV_FILTER=auto|on|off` — `auto` (default) uses filtering when
  available; `on` fails if it is unavailable; `off` always mounts all of
  `/dev`.
* `KIRE_DEV_INCLUDE=pattern,...` — override the allowlist (supports `*`/`?`;
  `null` is always kept).
* `KIRE_DEV_EXCLUDE=pattern,...` — add a denylist.

When the host kernel supports team jails (`kire info` reports
`Team jails: available`), kire enters a new jail in the child before `execve()`.
The container team then only sees and signals teams in its own jail, and
processes it forks inherit the jail. Detection looks up `enter_team_jail()`
dynamically and verifies it with a short forked probe, so the same binary
works on hosts without the syscall.

The child process is configured with Rust's `CommandExt::pre_exec` and libc:

```
setsid (optional) -> chroot(rootfs) -> chdir(cwd)
    -> enter_team_jail (when available) -> setgid/setuid -> execve
```

No Linux namespaces, cgroups, seccomp, or network namespaces are involved;
Haiku does not have those facilities. Isolation is therefore **filesystem
confinement plus optional team-jail process isolation**, not a security
boundary. Do not run untrusted images or bind untrusted host paths.

### Images

Images are stored content-addressed:

```
~/.local/share/kire/
  blobs/sha256/<hex>       # manifests, configs, compressed layers
  images/<manifest-hex>/
    image.json             # metadata, parsed manifest/config
    manifest.json
    config.json
    rootfs/                # materialized layers
  tags.json                # name:tag -> manifest digest
```

`pull` follows OCI Distribution: `/v2/` auth challenge, token endpoint,
manifest index/manifest selection, config and layer blobs, digest verification,
then layers are applied in order. `save`/`load` use the OCI image layout
(`oci-layout`, `index.json`, `blobs/sha256/...`).

`build` starts from the base image rootfs, snapshots it before and after each
modifying instruction, and emits an OCI layer containing only added/changed
files plus whiteouts for deletions. Layer `diff_ids` are computed over the
uncompressed tar; the stored blob is gzip-compressed.

## CLI overview

```
kire bootstrap [--tag haiku:latest] [--package-dir DIR] [--package GLOB]
kire pull [--platform OS/ARCH] [-u USER] [-p PASS] [--no-tls-verify] IMAGE
kire push [-u USER] [-p PASS] [--no-tls-verify] IMAGE
kire login [-u USER] [-p PASS | --password-stdin] [--get-login] [--no-tls-verify] REGISTRY
kire logout REGISTRY
kire images [-q]
kire rmi [-f] IMAGE...
kire tag SRC DST
kire run [OPTIONS] IMAGE [COMMAND...]
kire create [OPTIONS] IMAGE [COMMAND...]
kire start CONTAINER...
kire stop [-t SECS] CONTAINER...
kire restart [-t SECS] CONTAINER...
kire ps [-a] [-q]
kire rm [-f] CONTAINER...
kire exec [-e KEY=VAL] [-w DIR] [-u USER] CONTAINER COMMAND...
kire logs [-f] CONTAINER
kire inspect TARGET...
kire build [-t TAG] [-f Containerfile|Dockerfile] [--build-arg K=V] CONTEXT
kire import [-t TAG] FILE REF
kire export [--gzip] IMAGE FILE
kire save -o FILE IMAGE
kire load -i FILE [-t TAG]
kire info
```

`run` options include `-d`, `--name`, `--rm`, `-e`, `--env-file`, `-w`, `-u`,
`--entrypoint`, `-v`, and `--allow-foreign`.

Global options are `--root DIR` and `--dev-filter auto|on|off`. The latter is
equivalent to `KIRE_DEV_FILTER` and only affects how `/dev` is mounted.

## Compatibility

> Feature compatibility differs between the various *iku distributions. kire will
> detect various security features and use what the host OS provides. (kire info shows the list)

| Feature            | Description                                        | Haiku                                       | R5 OS | RenkuOS |
|--------------------|----------------------------------------------------|---------------------------------------------|-------|---------|
| bindfs filtering   | Improved security via limited devfs access         | [No](https://dev.haiku-os.org/ticket/20556) | No    | [Yes](https://github.com/RenkuOS/Source/commit/f5afc2585ac97e977d7b0bb59107567ed9d6cf29) |
| team jails         | Ability for container teams to be jailed from host | [No](https://dev.haiku-os.org/ticket/19455) | No    | [Yes](https://github.com/RenkuOS/Source/commit/942602f6a1b294922d35147c20797f1c37824595) |

## Limitations

* **Linux images run in a VM, not natively.** Linux ELF binaries and Linux
  syscalls are not emulated: each Linux container is its own QEMU VM (see
  "Linux images"). Only Linux images of the host's architecture run; a
  Linux image of another architecture is always refused. Images that are
  neither Haiku nor Linux are refused unless `--allow-foreign` is passed
  (and then the exec fails).
* **Linux images: no `export`.** Their files live on a VM disk, not on BFS;
  `kire export` refuses them (use `kire save`). `-v` volumes are shared live
  only with a QEMU that has 9p (virtfs) support; otherwise they must be
  read-only (`:ro`) and are copied in at start, so the container doesn't
  see host-side changes. In live volumes, `chown` to another owner fails on
  Linux hosts, creating many small files is slow (~2 ms each), and writes
  not yet flushed are lost if the VM is killed.
* No namespaces, cgroups, PID isolation, network isolation, or capability
  model. On hosts with team-jail support a container only sees and signals
  teams in its own jail; otherwise it shares the host process table. The
  container shares the host network and the devices exposed through `/dev`.
* Container rootfs is a full copy. BFS has no hard links, reflinks, or
  overlayfs, so each container consumes its image size on disk. `--rm` is
  recommended for ephemeral workloads.
* BFS cannot store device nodes; image layers that contain them skip those
  entries with a warning. `/dev` is supplied at runtime instead.
* Haiku extended attributes are not carried through OCI tar layers or
  `save`/`load`; the materialized image rootfs created by `bootstrap` keeps the
  attributes written by `package extract`, but exporting and re-importing it
  does not.
* The base image includes a userland set of packages, not a working
  `pkgman`/packagefs. Add extra packages at base-build time with
  `kire bootstrap --package GLOB`.
* `load` reads the first manifest in an OCI index; multi-platform OCI layout
  archives are not selected per platform.
* zstd-compressed OCI layers are not implemented yet; gzip and plain tar work.
* Haiku images: no TTY allocation (`-t`/`-i` are accepted and ignored) and
  no port publishing; Linux images have both. No health checks, no
  multi-stage builds, no `ADD` URL/tar auto-extraction, and no
  `.dockerignore`.
* Haiku images: attached `run`/`exec` inherit the terminal; only detached
  runs capture `logs` in `stdio.log`.
* `push` is implemented against the standard registry v2 upload flow but is
  less battle-tested than `pull`.
* Registry credentials are stored inline in a Docker-compatible `auths` file;
  external `credsStore`/credential helper configurations are not read.
* The store has no global lock. Linux containers and image disks are
  locked (a container can't be started or removed while another kire runs
  it; an image disk is made once, and
  `kire vm prune` skips disks in use), but other concurrent mutating
  commands, and anything on Haiku containers, can race.

## Store location

Defaults to `$HOME/.local/share/kire`. Override with `--root DIR` or
`KIRE_ROOT`.

Registry credentials default to `$HOME/.config/kire/auth.json` and can be
overridden with `KIRE_AUTHFILE`.

## Testing Linux images on Renku

`tests/linux-vm.sh` is an end-to-end check of Linux images, run on Renku
itself: pull (alpine, debian), run, exit codes, stdin, `-it`, `-d` with
`ps`/`logs`/`exec`/`stop`/`start`/`rm`, `-p`, `--network none`, `-v` (read-only,
and that read-write is refused), `kire build` FROM alpine, `save`/`load`, and a Haiku image
next to them. It prints PASS/FAIL per check and exits non-zero on failure. It
uses its own store (`~/kire-test-root`), so your images are left alone.

```sh
sh tests/linux-vm.sh                    # inside Renku
T_ONLY="run exit" sh tests/linux-vm.sh  # only some checks
```

From a development machine, `tests/run-on-renku.sh [REF]` copies a git ref
into a Renku VM over SSH (`VM=<ssh alias>`), builds it with
`cargo build --release` and runs the checks there; `KIT=<dir>` uses a local
kernel + initramfs as `KIRE_VMKIT`, `ACCEL=tcg` forces software emulation.
The `-it` checks need a terminal, so the runner calls them over `ssh -tt`.

Measured in a Renku x86_64 VM (hrev60072+4685) that itself runs under KVM,
so NVMM is nested and slower than on real hardware: the guest kernel reaches
its init in about 2.4 s, `kire run --rm alpine:3.20 echo hi` takes about 4 s
(2.4 s under TCG, where booting is cheaper when nested), and a shell loop of
300,000 iterations takes 5 s under NVMM against 7.6 s under TCG. All 75
checks pass there, under NVMM and under TCG.

## Legal

* Haiku® and the HAIKU logo® are registered trademarks of Haiku, Inc. and are developed by the Haiku Project.
* Docker is a trademark or registered trademark of Docker, Inc. in the United States and/or other countries.

All third-party trademarks are the property of their respective owners and are used solely for identification and reference purposes. Their use does not imply any affiliation with, endorsement by, sponsorship by, or approval from their respective owners.

## License

MIT. See `LICENSE`.
