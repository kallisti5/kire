# kire

![logo](docs/kire.svg)

A small Rust-based podman/docker-like container engine for *iku compatible operating systems such as [RenkuOS](https://renkuos.org), [R5 OS](https://r5-operating-system.github.io), and [Haiku](https://haiku-os.org). Linux is supported as well but not the primary audience.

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

Linux images can be stored, tagged, exported, inspected, and pushed, but they
cannot be executed on Haiku: there is no Linux syscall emulation here. The
engine executes **Haiku binaries**, with Haiku's native `chroot()` as the
isolation primitive.

<img src="docs/iku-compatible.svg" height="32" alt="*iku Compatible">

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
* `import`, `export`, `save`, `load` — rootfs tars and OCI image-layout tars.
* OCI layer handling: gzip/plain tar, whiteouts, opaque directories, hardlink
  fallback (BFS has no hard links), and safe symlink resolution below the
  rootfs.
* Per-container writable rootfs, detached supervisor process, exit-code and
  log capture.
* `-v HOST:CONTAINER[:ro]` bind mounts via Haiku's `bindfs`.
* Native `/dev` provided by a read-only `bindfs` mount of the host's `/dev`.
  When the installed bindfs supports `include`/`exclude`, `/dev` is filtered
  to a safe set of device nodes; otherwise kire falls back to the full mount.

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

The child process is configured with Rust's `CommandExt::pre_exec` and libc:

```
setsid (optional) -> chroot(rootfs) -> chdir(cwd) -> setgid/setuid -> execve
```

No Linux namespaces, cgroups, seccomp, or network namespaces are involved;
Haiku does not have those facilities. Isolation is therefore **filesystem
confinement**, not a security boundary. Do not run untrusted images or bind
untrusted host paths.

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

## Limitations

* **Haiku binaries only.** OCI is used as a packaging/transport format; Linux
  ELF binaries and Linux syscalls are not emulated. `pull alpine` works, but
  `run alpine` intentionally refuses unless `--allow-foreign` is passed (and
  then the exec fails).
* No namespaces, cgroups, PID isolation, network isolation, or capability
  model. The container shares the host network, process table, and devices
  exposed through `/dev`.
* `/dev` is a read-only bindfs mount of the host `/dev`. With a bindfs that
  supports `include`/`exclude` it is filtered to safe device nodes; with an
  older bindfs the full host `/dev` is exposed. Even filtered, chroot is not a
  security boundary.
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
* No TTY allocation (`-t`/`-i` podman flags), no port publishing, no health
  checks, no multi-stage builds, no `ADD` URL/tar auto-extraction, and no
  `.dockerignore`.
* Attached `run`/`exec` inherit the terminal; only detached runs capture
  `logs` in `stdio.log`.
* `push` is implemented against the standard registry v2 upload flow but is
  less battle-tested than `pull`.
* Registry credentials are stored inline in a Docker-compatible `auths` file;
  external `credsStore`/credential helper configurations are not read.
* The store has no cross-process lock; concurrent mutating commands can race.

## Store location

Defaults to `$HOME/.local/share/kire`. Override with `--root DIR` or
`KIRE_ROOT`.

Registry credentials default to `$HOME/.config/kire/auth.json` and can be
overridden with `KIRE_AUTHFILE`.

## Legal

Haiku is a registered trademark of Haiku, Inc.

## License

MIT. See `LICENSE`.
