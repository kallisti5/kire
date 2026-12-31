//! Running Linux containers in VMs: create, launch QEMU, relay the
//! virtio-serial channels, the ctl protocol, exec, stop. See
//! docs/linux-vm-design.md.

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::container::{self, ContainerState, CreateOptions, MountSpec};
use crate::store::{ImageRecord, Store};
use crate::util;
use crate::vm::{self, Arch, Drive, PortMap, VmSettings};

const SPEC_KEY: &str = "kire.vm";

// ======================================================================
// create
// ======================================================================

/// Create a Linux container: a qcow2 disk backed by the image's disk, and
/// config.json with the process and VM settings.
pub fn create(
    store: &Store,
    image: &ImageRecord,
    options: &CreateOptions,
    id: &str,
    name: &str,
    dir: &Path,
) -> Result<ContainerState> {
    let arch = vm::linux_image_arch(&image.config)?;
    if options.mounts.len() > vm::MAX_SHARES {
        bail!(
            "too many volumes for a Linux container ({} > {})",
            options.mounts.len(),
            vm::MAX_SHARES
        );
    }
    if options.mounts.iter().any(|mount| !mount.readonly) {
        // Checked again at each start (QEMU or the kit may change).
        let sharing = vm::volume_sharing(
            &vm::require_qemu(arch)?,
            &vm::ensure_kit(store, arch)?.version,
        );
        crate::vmvol::require_shareable(&options.mounts, &sharing)?;
    }
    let settings_in = &options.vm;
    let network = settings_in.network.clone().unwrap_or_else(|| "user".into());
    if network != "user" && network != "none" {
        bail!("--network must be user or none for Linux containers, not {network}");
    }
    let ports = settings_in
        .publish
        .iter()
        .map(|value| vm::parse_publish(value))
        .collect::<Result<Vec<_>>>()?;
    if network == "none" && !ports.is_empty() {
        bail!("-p needs a network; it can't be used with --network none");
    }
    let memory_mb = match &settings_in.memory {
        Some(value) => vm::parse_memory(value)?,
        None => vm::DEFAULT_MEMORY_MB,
    };
    let cpus = settings_in.cpus.unwrap_or(vm::DEFAULT_CPUS);
    if cpus == 0 || cpus > 64 {
        bail!("--cpus must be between 1 and 64");
    }
    let image_disk = ensure_image_disk(store, image)?;
    let _ = arch;
    fs::create_dir_all(dir.join("logs"))?;
    vm::create_qcow2(
        &dir.join("disk.qcow2"),
        vm::IMAGE_DISK_SIZE,
        Some(&image_disk),
    )?;

    let image_cfg = &image.config.config;
    let hostname = id[..id.len().min(12)].to_string();
    let mut env = container::merge_env(&image_cfg.env, &options.env);
    let defaults = [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        ("HOSTNAME", hostname.as_str()),
    ];
    for (key, value) in defaults {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key.to_string(), value.to_string()));
        }
    }
    if settings_in.tty && !env.iter().any(|(key, _)| key == "TERM") {
        env.push(("TERM".into(), "xterm".into()));
    }
    env.sort();
    let argv = container::resolve_argv(
        &image.config,
        &options.user_args,
        options.entrypoint.as_deref(),
    )?;
    let cwd = options
        .workdir
        .clone()
        .or_else(|| Some(image_cfg.working_dir.clone()).filter(|w| !w.is_empty()))
        .unwrap_or_else(|| "/".into());
    if !cwd.starts_with('/') {
        bail!("working directory must be absolute: {cwd}");
    }
    let user = options
        .user
        .clone()
        .unwrap_or_else(|| image_cfg.user.clone());
    let settings = VmSettings {
        memory_mb,
        cpus,
        network,
        ports,
        tty: settings_in.tty,
        interactive: settings_in.interactive,
        user: user.clone(),
        hostname: hostname.clone(),
    };
    let env_vec: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let spec = json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": settings.tty,
            "user": {"username": user},
            "args": argv,
            "env": env_vec,
            "cwd": cwd,
        },
        "hostname": hostname,
        "mounts": options.mounts.iter().map(|m| json!({
            "destination": m.target, "type": "volume", "source": m.source,
            "options": [if m.readonly { "ro" } else { "rw" }],
        })).collect::<Vec<_>>(),
        "annotations": {
            "org.kire.image": image.digest,
            "org.kire.container": id,
            "org.kire.runtime": vm::RUNTIME_LINUX_VM,
        },
        SPEC_KEY: settings,
    });

    let state = ContainerState {
        id: id.to_string(),
        name: name.to_string(),
        image: image.digest.clone(),
        image_digest: image.digest.clone(),
        created: util::now_rfc3339(),
        created_unix: util::now_unix(),
        status: "created".to_string(),
        pid: 0,
        pgid: 0,
        supervisor_pid: 0,
        exit_code: None,
        started_at: None,
        finished_at: None,
        auto_remove: options.auto_remove,
        mounts: options.mounts.clone(),
        active_mounts: Vec::new(),
        error: None,
        rootfs: String::new(),
        runtime: vm::RUNTIME_LINUX_VM.to_string(),
    };
    util::write_json(&container::config_path(dir), &spec)?;
    container::save_state(dir, &state)?;
    Ok(state)
}

// ======================================================================
// image disks (unpack mode)
// ======================================================================

/// Held shared by every kire process that uses an image disk (until it
/// exits), exclusively by `kire vm prune` while it deletes one.
pub fn image_disk_users_lock(disk: &Path) -> PathBuf {
    disk.with_file_name("linux.qcow2.users")
}

/// Held while the image disk is being made.
fn image_disk_make_lock(disk: &Path) -> PathBuf {
    disk.with_file_name("linux.qcow2.lock")
}

/// The lock for making `disk`, if nobody is making it now.
pub fn try_lock_image_disk_making(disk: &Path) -> Result<Option<vm::FileLock>> {
    vm::FileLock::try_exclusive(&image_disk_make_lock(disk))
}

/// Unfinished disks of interrupted unpacks (`linux.qcow2.tmp-*`) next to `disk`.
pub fn image_disk_leftovers(disk: &Path) -> Vec<PathBuf> {
    let Some(dir) = disk.parent() else {
        return Vec::new();
    };
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("linux.qcow2.tmp-")
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Locks this process keeps until it exits (see `ensure_image_disk`).
static HELD_LOCKS: Mutex<Vec<vm::FileLock>> = Mutex::new(Vec::new());

/// The filesystem UUID for an image's disk: the first 16 bytes of its
/// manifest digest with version/variant bits set, so that making the disk
/// again gives the same filesystem identity.
fn disk_uuid(digest: &str) -> Option<String> {
    let hex = digest.rsplit(':').next()?;
    if hex.len() < 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut h: Vec<u8> = hex[..32].to_ascii_lowercase().into_bytes();
    // RFC 9562 version 8 (custom) and variant 10.
    h[12] = b'8';
    let variant = u8::from_str_radix(std::str::from_utf8(&h[16..17]).ok()?, 16).ok()?;
    h[16] = b"89ab"[(variant & 3) as usize];
    let h = String::from_utf8(h).ok()?;
    Some(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// `<store>/images/<hex>/linux.qcow2`, made by an unpack VM the first time.
/// Containers' disks and build disks refer to it by path, so it is made once
/// (one kire at a time, under a lock) and never replaced; this process keeps
/// `kire vm prune` away from it until it exits.
pub fn ensure_image_disk(store: &Store, image: &ImageRecord) -> Result<PathBuf> {
    let path = vm::image_disk_path(store, &image.digest)?;
    let users = vm::FileLock::shared(&image_disk_users_lock(&path))?;
    HELD_LOCKS.lock().unwrap().push(users);
    if path.is_file() {
        return Ok(path);
    }
    let _making = vm::FileLock::exclusive(&image_disk_make_lock(&path))?;
    if path.is_file() {
        // Another kire made it while we waited.
        return Ok(path);
    }
    for leftover in image_disk_leftovers(&path) {
        let _ = fs::remove_file(leftover);
    }
    let arch = vm::linux_image_arch(&image.config)?;
    let mut layers = Vec::new();
    for layer in &image.manifest.layers {
        let blob = store.blob_path(&layer.digest)?;
        if !blob.is_file() {
            bail!("missing layer blob {}; pull the image again", layer.digest);
        }
        layers.push((blob, layer.media_type.clone()));
    }
    eprintln!(
        "kire: preparing the disk for {} ({} layers, once per image)",
        image.short_digest(),
        layers.len()
    );
    let tmp = path.with_file_name(format!("linux.qcow2.tmp-{}", util::random_hex(4)));
    let uuid = disk_uuid(&image.digest);
    let result = unpack_layers(store, arch, &tmp, None, &layers, uuid)
        .and_then(|()| fs::rename(&tmp, &path).context("installing the image disk"));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    Ok(path)
}

/// Unpack mode: make `out` (a new qcow2, optionally backed by `backing`)
/// and apply `layers` (blob path, media type) in order inside a VM.
pub fn unpack_to_disk(
    store: &Store,
    arch: Arch,
    out: &Path,
    backing: Option<&Path>,
    layers: &[(PathBuf, String)],
) -> Result<()> {
    unpack_layers(store, arch, out, backing, layers, None)
}

fn unpack_layers(
    store: &Store,
    arch: Arch,
    out: &Path,
    backing: Option<&Path>,
    layers: &[(PathBuf, String)],
    uuid: Option<String>,
) -> Result<()> {
    vm::create_qcow2(out, vm::IMAGE_DISK_SIZE, backing)?;
    let mut extra = Vec::new();
    let mut entries = Vec::new();
    for (index, (blob, media_type)) in layers.iter().enumerate() {
        entries.push(json!({"dev": vm::dev_name(index + 2), "media_type": media_type}));
        extra.push(Drive {
            path: blob.clone(),
            format: "raw",
            readonly: true,
        });
    }
    let mut config = json!({"mode": "unpack", "layers": entries, "mkfs": backing.is_none()});
    if let Some(uuid) = uuid {
        // Kits that know it make the filesystem with this UUID and hash seed.
        config["uuid"] = json!(uuid);
    }
    let work = TempDir::new(store, "unpack")?;
    let launch = Launch {
        arch,
        memory_mb: vm::DEFAULT_MEMORY_MB,
        cpus: vm::DEFAULT_CPUS,
        vda: Drive {
            path: out.to_path_buf(),
            format: "qcow2",
            readonly: false,
        },
        extra,
        shares: Vec::new(),
        config,
        ports: None,
        work_dir: work.0.clone(),
        run_dir: work.0.join("run"),
    };
    let outcome = run_vm(store, &launch, Relay::Quiet, |_| Ok(()))?;
    if INTERRUPTED.swap(false, Ordering::Relaxed) {
        bail!("interrupted");
    }
    match outcome {
        Outcome::Done => Ok(()),
        Outcome::Error { msg, .. } => bail!("unpacking the image failed: {msg}"),
        Outcome::Exit(code) => bail!("unpacking the image failed (code {code})"),
        Outcome::NoResult(tail) => bail!("the unpack VM exited without a result{tail}"),
    }
}

/// Run one VM in the foreground with the command's stdout/stderr relayed
/// to ours (no stdin), network "user". For `kire build`.
pub fn run_foreground(
    store: &Store,
    arch: Arch,
    config: &Value,
    vda: Drive,
    extra: Vec<Drive>,
) -> Result<i32> {
    let work = TempDir::new(store, "vm")?;
    let launch = Launch {
        arch,
        memory_mb: vm::DEFAULT_MEMORY_MB,
        cpus: vm::DEFAULT_CPUS,
        vda,
        extra,
        shares: Vec::new(),
        config: config.clone(),
        ports: Some(Vec::new()),
        work_dir: work.0.clone(),
        run_dir: work.0.join("run"),
    };
    let relay = Relay::Terminal {
        interactive: false,
        tty: false,
    };
    let build = config.get("mode").and_then(Value::as_str) == Some("build");
    let tracker = Arc::new(Mutex::new(Tracker::default()));
    let outcome = run_vm_tracked(store, &launch, relay, |_| Ok(()), tracker.clone())?;
    let done = tracker.lock().unwrap().done;
    match outcome {
        Outcome::Exit(0) if build && !done => bail!("the build VM did not deliver the layer"),
        Outcome::Exit(code) => Ok(code),
        Outcome::Done => Ok(0),
        Outcome::Error { kind, msg } => {
            eprintln!("kire: {msg}");
            Ok(if kind == "notfound" { 127 } else { 126 })
        }
        Outcome::NoResult(tail) => {
            eprintln!("kire: VM exited without a result{tail}");
            Ok(125)
        }
    }
}

/// `<store>/tmp/<prefix>-*` work directory of an unpack or build VM, locked
/// while in use so `kire vm prune` can clean up ones left by a killed kire.
struct TempDir(PathBuf, #[allow(dead_code)] vm::FileLock);

pub const TEMP_DIR_PREFIXES: [&str; 2] = ["unpack-", "vm-"];
pub const TEMP_DIR_LOCK: &str = "in-use.lock";

impl TempDir {
    fn new(store: &Store, prefix: &str) -> Result<TempDir> {
        store.ensure()?;
        // Keep socket paths short: <store>/tmp/<prefix>-<8 hex>/run/ctl.sock
        let dir = store
            .tmp_dir()
            .join(format!("{prefix}-{}", util::random_hex(4)));
        fs::create_dir_all(&dir)?;
        let lock = vm::FileLock::exclusive(&dir.join(TEMP_DIR_LOCK))?;
        Ok(TempDir(dir, lock))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ======================================================================
// container lifecycle
// ======================================================================

fn settings_of(spec: &Value) -> Result<VmSettings> {
    serde_json::from_value(spec.get(SPEC_KEY).cloned().unwrap_or(Value::Null))
        .context("container config has no VM settings")
}

fn process_of(spec: &Value) -> (Vec<String>, Vec<String>, String) {
    let process = spec.get("process");
    let strings = |key: &str| -> Vec<String> {
        process
            .and_then(|p| p.get(key))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let cwd = process
        .and_then(|p| p.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    (strings("args"), strings("env"), cwd)
}

fn env_pairs(env: &[String]) -> Vec<(String, String)> {
    env.iter()
        .filter_map(|item| item.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn run_dir(store: &Store, id: &str) -> PathBuf {
    store.root.join("run").join(id)
}

/// `<container>/run.lock` is held by the process that runs a Linux
/// container (the supervisor, or a foreground `kire run`) from start until
/// it has saved the final state. For stop and rm:
/// never creates the file (a `--rm` supervisor may be deleting the
/// directory); Missing means the container never ran or is gone.
pub fn lock_container(dir: &Path) -> Result<vm::TryLock> {
    vm::FileLock::try_exclusive_existing(&dir.join("run.lock"))
}

/// Take the run lock to start the container, with an error if it is in use.
pub fn claim_container(dir: &Path, name: &str) -> Result<vm::FileLock> {
    vm::FileLock::try_exclusive(&dir.join("run.lock"))?.with_context(|| {
        format!("container {name} is running or still shutting down; stop it first")
    })
}

const RUN_LOCK_FD_ENV: &str = "KIRE_RUN_LOCK_FD";

/// Let the supervisor spawned next inherit `lock` (it reads the descriptor
/// number from the environment); call `end_lock_handover` after spawning.
pub fn begin_lock_handover(lock: &vm::FileLock) {
    use std::os::fd::AsRawFd;
    let fd = lock.file().as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
    }
    std::env::set_var(RUN_LOCK_FD_ENV, fd.to_string());
}

pub fn end_lock_handover() {
    std::env::remove_var(RUN_LOCK_FD_ENV);
}

/// The run lock handed over by `kire start`, if this process got it.
fn inherited_lock(dir: &Path) -> Option<vm::FileLock> {
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::fs::MetadataExt;
    let fd: libc::c_int = std::env::var(RUN_LOCK_FD_ENV).ok()?.parse().ok()?;
    std::env::remove_var(RUN_LOCK_FD_ENV);
    if fd < 0 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return None;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let expected = fs::metadata(dir.join("run.lock")).ok();
    let same = match (file.metadata().ok(), expected) {
        (Some(a), Some(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    if !same {
        // Not ours: leave the descriptor alone.
        let _ = file.into_raw_fd();
        return None;
    }
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some(vm::FileLock::from_file(file))
}

/// `kire run` without -d: this process is the supervisor.
pub fn start_foreground(
    store: &Store,
    dir: &Path,
    mut state: ContainerState,
) -> Result<ContainerState> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let relay = Relay::Terminal {
        interactive: settings.interactive,
        tty: settings.tty,
    };
    run_container(store, dir, &mut state, relay)?;
    auto_remove(dir, &state);
    Ok(state)
}

/// `kire __supervise` for a Linux container (detached runs).
pub fn supervise(store: &Store, dir: &Path, mut state: ContainerState) -> Result<i32> {
    let _lock = match inherited_lock(dir) {
        Some(lock) => lock,
        None => claim_container(dir, &state.name)?,
    };
    run_container(
        store,
        dir,
        &mut state,
        Relay::Log(dir.join("logs/stdio.log")),
    )?;
    let code = state.exit_code.unwrap_or(0);
    auto_remove(dir, &state);
    Ok(code)
}

/// `--rm`.
fn auto_remove(dir: &Path, state: &ContainerState) {
    if state.auto_remove {
        let _ = fs::remove_dir_all(dir);
    }
}

fn run_container(
    store: &Store,
    dir: &Path,
    state: &mut ContainerState,
    relay: Relay,
) -> Result<()> {
    let result = run_container_inner(store, dir, state, relay);
    let (code, error) = match result {
        Ok((code, error)) => (code, error),
        Err(err) => (125, Some(format!("{err:#}"))),
    };
    // A concurrent `kire stop` may have marked the container stopped.
    let stopped = container::load_state(dir)
        .map(|s| s.status == "stopped")
        .unwrap_or(false);
    state.status = if stopped { "stopped" } else { "exited" }.to_string();
    state.exit_code = Some(code);
    state.error = error;
    state.finished_at = Some(util::now_rfc3339());
    state.pid = 0;
    state.pgid = 0;
    state.supervisor_pid = 0;
    let _ = fs::remove_dir_all(run_dir(store, &state.id));
    if dir.exists() {
        container::save_state(dir, state)?;
    }
    Ok(())
}

fn run_container_inner(
    store: &Store,
    dir: &Path,
    state: &mut ContainerState,
    relay: Relay,
) -> Result<(i32, Option<String>)> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let image = store
        .load_image(&state.image_digest)
        .context("the container's image is gone")?;
    let arch = vm::linux_image_arch(&image.config)?;
    let (argv, env, cwd) = process_of(&spec);
    let disk = dir.join("disk.qcow2");
    if !disk.is_file() {
        bail!("container disk {} is missing", disk.display());
    }

    let (rows, cols) = match relay {
        Relay::Terminal { tty: true, .. } => terminal_size().unwrap_or((24, 80)),
        _ => (24, 80),
    };
    let interactive = match relay {
        // Detached with -i: stdin stays open (never EOF), like `docker run -di`.
        Relay::Log(_) => settings.interactive,
        Relay::Terminal { interactive, .. } => interactive,
        Relay::Quiet => false,
    };
    let (extra, shares, volume_entries) = match volume_drives(store, arch, dir, &state.mounts, 2) {
        Ok(drives) => drives,
        Err(err) => {
            // Don't leave half-written volume disks behind.
            let _ = fs::remove_dir_all(dir.join("vol"));
            return Err(err);
        }
    };
    let env_pairs: Vec<[String; 2]> = env_pairs(&env).into_iter().map(|(k, v)| [k, v]).collect();
    let config = json!({
        "mode": "run",
        "argv": argv,
        "env": env_pairs,
        "cwd": cwd,
        "user": settings.user,
        "hostname": settings.hostname,
        "tty": settings.tty,
        "stdin": interactive,
        "rows": rows,
        "cols": cols,
        "network": settings.network,
        "dns": ["10.0.2.3"],
        "volumes": volume_entries,
        "keep_running": false,
    });
    let launch = Launch {
        arch,
        memory_mb: settings.memory_mb,
        cpus: settings.cpus,
        vda: Drive {
            path: disk,
            format: "qcow2",
            readonly: false,
        },
        extra,
        shares,
        config,
        ports: (settings.network == "user").then(|| settings.ports.clone()),
        work_dir: dir.to_path_buf(),
        run_dir: run_dir(store, &state.id),
    };
    let state_cell = Mutex::new(state.clone());
    let outcome = run_vm(store, &launch, relay, |pid| {
        let mut s = state_cell.lock().unwrap();
        s.status = "running".into();
        s.pid = pid as i32;
        s.pgid = 0;
        s.supervisor_pid = std::process::id() as i32;
        s.started_at = Some(util::now_rfc3339());
        s.finished_at = None;
        s.exit_code = None;
        s.error = None;
        container::save_state(dir, &s)
    });
    *state = state_cell.into_inner().unwrap();
    // Volume disks are read-only copies; shared volumes need nothing.
    let _ = fs::remove_dir_all(dir.join("vol"));
    Ok(match outcome? {
        Outcome::Exit(code) => (code, None),
        Outcome::Done => (0, None),
        Outcome::Error { kind, msg } => (if kind == "notfound" { 127 } else { 126 }, Some(msg)),
        Outcome::NoResult(tail) => (125, Some(format!("VM exited without a result{tail}"))),
    })
}

/// -v for Linux containers: 9p shares, or read-only tar disks without 9p
/// (see vmvol.rs).
fn volume_drives(
    store: &Store,
    arch: Arch,
    dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
) -> Result<(Vec<Drive>, Vec<vm::Share>, Vec<Value>)> {
    if mounts.is_empty() {
        return Ok(Default::default());
    }
    let sharing = vm::volume_sharing(
        &vm::require_qemu(arch)?,
        &vm::ensure_kit(store, arch)?.version,
    );
    let volumes =
        crate::vmvol::prepare_volumes(&dir.join("vol"), mounts, first_dev, &store.root, &sharing)?;
    let mut drives = Vec::new();
    let mut shares = Vec::new();
    for volume in &volumes {
        match &volume.kind {
            crate::vmvol::VolumeKind::Tar { disk, .. } => drives.push(Drive {
                path: disk.clone(),
                format: "raw",
                readonly: true,
            }),
            crate::vmvol::VolumeKind::NineP { .. } => shares.extend(volume.share()),
        }
    }
    let entries = volumes.iter().map(|v| v.config_entry()).collect();
    Ok((drives, shares, entries))
}

/// How long `stop` gives init, after the timeout, to kill the command, sync
/// and power off before it kills QEMU.
const GRACEFUL_KILL: Duration = Duration::from_secs(3);

/// `kire stop` for a Linux container: ask init to signal the command, after
/// the timeout to kill it (init then syncs and powers off), kill QEMU
/// [`GRACEFUL_KILL`] later, then wait for the supervisor to save the final
/// state.
pub fn stop(
    store: &Store,
    dir: &Path,
    state: ContainerState,
    timeout_secs: u64,
) -> Result<ContainerState> {
    let me = std::process::id() as i32;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut signalled = 0;
    let mut killed: Option<Instant> = None;
    let mut graceful: Option<Instant> = None;
    let mut waiting_since: Option<Instant> = None;
    let mut told = false;
    let _lock = loop {
        let current = container::load_state(dir).unwrap_or_else(|_| state.clone());
        let mut vm_alive = current.status == "running" && util::is_alive(current.pid);
        if vm_alive {
            let term = json!({"t": "signal", "sig": libc::SIGTERM});
            if signalled != current.pid && api_send(store, &current.id, &term).is_ok() {
                signalled = current.pid;
            }
            match killed {
                // At the deadline, first have init kill the command: it then
                // syncs (write-back of live volumes) and powers off. QEMU
                // itself is killed only if that doesn't end it soon.
                None if Instant::now() >= deadline && graceful.is_none() => {
                    let kill = json!({"t": "signal", "sig": libc::SIGKILL});
                    graceful = Some(Instant::now());
                    if api_send(store, &current.id, &kill).is_err() {
                        graceful = Instant::now().checked_sub(GRACEFUL_KILL);
                    }
                }
                None if graceful.is_some_and(|at| at.elapsed() >= GRACEFUL_KILL) => {
                    let _ = util::signal_pid(current.pid, libc::SIGKILL);
                    killed = Some(Instant::now());
                }
                // A pid that outlives SIGKILL is not QEMU any more.
                Some(at) if at.elapsed() > Duration::from_secs(2) => vm_alive = false,
                _ => {}
            }
        }
        if current.supervisor_pid == me {
            break None;
        }
        if !dir.exists() {
            break None; // --rm: the supervisor removed it
        }
        let lock = match lock_container(dir)? {
            vm::TryLock::Locked(lock) => Some(lock),
            vm::TryLock::Missing => None,
            vm::TryLock::Busy => {
                std::thread::sleep(Duration::from_millis(50));
                continue_waiting(&mut waiting_since, &mut told, vm_alive, &current.name);
                continue;
            }
        };
        if !vm_alive {
            break lock;
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut current = match container::load_state(dir) {
        Ok(current) => current,
        Err(_) => state.clone(),
    };
    current.status = "stopped".into();
    current.pid = 0;
    current.pgid = 0;
    current.supervisor_pid = 0;
    if killed.is_some() || graceful.is_some() {
        current.exit_code = Some(137);
    } else if current.exit_code.is_none() {
        current.exit_code = Some(143);
    }
    current.finished_at.get_or_insert_with(util::now_rfc3339);
    if dir.exists() {
        container::save_state(dir, &current)?;
    }
    Ok(current)
}

/// Say once, after 2 s, that stop is waiting for the supervisor.
fn continue_waiting(since: &mut Option<Instant>, told: &mut bool, vm_alive: bool, name: &str) {
    let since = since.get_or_insert_with(Instant::now);
    if !vm_alive && !*told && since.elapsed() > Duration::from_secs(2) {
        eprintln!("kire: waiting for container {name} to shut down");
        *told = true;
    }
}

fn api_send(store: &Store, id: &str, msg: &Value) -> Result<()> {
    let mut stream = UnixStream::connect(run_dir(store, id).join("api.sock"))?;
    writeln!(stream, "{msg}")?;
    Ok(())
}

/// `kire exec` into a running Linux container.
#[allow(clippy::too_many_arguments)]
pub fn exec(
    store: &Store,
    dir: &Path,
    state: &ContainerState,
    argv: Vec<String>,
    env_extra: Vec<(String, String)>,
    workdir: Option<String>,
    user: Option<String>,
    interactive: bool,
    tty: bool,
) -> Result<i32> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let (_, env, cwd) = process_of(&spec);
    let cwd = workdir.unwrap_or(cwd);
    if !cwd.starts_with('/') {
        bail!("working directory must be absolute: {cwd}");
    }
    let mut env = env_pairs(&env);
    for (key, value) in env_extra {
        env.retain(|(existing, _)| existing != &key);
        env.push((key, value));
    }
    if tty && !env.iter().any(|(k, _)| k == "TERM") {
        env.push(("TERM".into(), "xterm".into()));
    }
    let env: Vec<[String; 2]> = env.into_iter().map(|(k, v)| [k, v]).collect();
    let mut stream = UnixStream::connect(run_dir(store, &state.id).join("api.sock"))
        .with_context(|| format!("container {} is not running", state.name))?;
    let request = json!({
        "t": "exec",
        "argv": argv,
        "env": env,
        "cwd": cwd,
        "user": user.unwrap_or(settings.user),
        "tty": tty,
        "stdin": interactive,
    });
    writeln!(stream, "{request}")?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    // Raw only when keys go to the container: with -t alone, ^C must stay a
    // signal for kire to forward.
    let raw_input = tty && interactive;
    let _raw = if raw_input { RawMode::enable() } else { None };

    if interactive {
        let writer = writer.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                        let msg = json!({"t": "exec_stdin", "data": data});
                        if send_line(&writer, &msg).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = send_line(&writer, &json!({"t": "exec_stdin_eof"}));
        });
    } else {
        send_line(&writer, &json!({"t": "exec_stdin_eof"}))?;
    }
    let signals = if raw_input {
        None
    } else {
        let writer = writer.clone();
        Some(SignalForwarder::install(move |sig| {
            if sig != libc::SIGWINCH {
                let _ = send_line(&writer, &json!({"t": "exec_signal", "sig": sig}));
            }
        })?)
    };

    let mut reader = BufReader::new(stream);
    let mut code = None;
    let mut line = Vec::new();
    while let Ok(Some(complete)) = read_line_capped(&mut reader, &mut line, MAX_LINE) {
        if !complete {
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match msg.get("t").and_then(Value::as_str).unwrap_or("") {
            "exec_out" => {
                let data = msg.get("data").and_then(Value::as_str).unwrap_or("");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap_or_default();
                if msg.get("fd").and_then(Value::as_i64) == Some(2) {
                    let mut err = std::io::stderr();
                    let _ = err.write_all(&bytes);
                    let _ = err.flush();
                } else {
                    let _ = util::write_stdout(&bytes);
                }
            }
            "exec_exit" => {
                code = msg.get("code").and_then(Value::as_i64).map(|c| c as i32);
                break;
            }
            "error" => {
                let text = msg
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("exec failed");
                drop(_raw);
                eprintln!("kire: {text}");
                let notfound = msg.get("kind").and_then(Value::as_str) == Some("notfound");
                return Ok(if notfound { 127 } else { 126 });
            }
            _ => {}
        }
    }
    drop(signals);
    match code {
        Some(code) => Ok(code),
        None => bail!("container {} stopped during exec", state.name),
    }
}

// ======================================================================
// launching a VM
// ======================================================================

/// Where the command's stdio goes.
#[derive(Clone, Debug)]
pub enum Relay {
    /// Our own stdin/stdout/stderr (foreground run/build).
    Terminal { interactive: bool, tty: bool },
    /// Appended to a log file (detached run).
    Log(PathBuf),
    /// Discarded (stderr with KIRE_VM_DEBUG) — unpack VMs.
    Quiet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Exit(i32),
    Error {
        kind: String,
        msg: String,
    },
    Done,
    /// QEMU exited without exit/error/done; the string is the tail of
    /// vm.log, formatted for appending to a message.
    NoResult(String),
}

pub struct Launch {
    pub arch: Arch,
    pub memory_mb: u32,
    pub cpus: u32,
    pub vda: Drive,
    /// vdc… (vdb is the config block, added by run_vm).
    pub extra: Vec<Drive>,
    /// Host folders exported over 9p.
    pub shares: Vec<vm::Share>,
    pub config: Value,
    /// None: no network.
    pub ports: Option<Vec<PortMap>>,
    /// Gets config.raw, logs/vm.log, logs/qemu.log.
    pub work_dir: PathBuf,
    /// Gets the sockets (kept short).
    pub run_dir: PathBuf,
}

#[derive(Default)]
struct Tracker {
    outcome: Option<Outcome>,
    done: bool,
    /// The guest sent {"t":"ready"}: its ports are open.
    ready: bool,
}

/// Start QEMU, relay until it exits, and report how the guest ended.
/// `on_started` gets QEMU's pid once the channels are connected.
pub fn run_vm(
    store: &Store,
    launch: &Launch,
    relay: Relay,
    on_started: impl FnOnce(u32) -> Result<()>,
) -> Result<Outcome> {
    run_vm_tracked(
        store,
        launch,
        relay,
        on_started,
        Arc::new(Mutex::new(Tracker::default())),
    )
}

static TCG_WARNED: AtomicI32 = AtomicI32::new(0);

fn run_vm_tracked(
    store: &Store,
    launch: &Launch,
    relay: Relay,
    on_started: impl FnOnce(u32) -> Result<()>,
    tracker: Arc<Mutex<Tracker>>,
) -> Result<Outcome> {
    let kit = vm::ensure_kit(store, launch.arch)?;
    let qemu = vm::require_qemu(launch.arch)?;
    let accel = vm::detect_accel(launch.arch);
    if accel == vm::Accel::Tcg && TCG_WARNED.swap(1, Ordering::Relaxed) == 0 {
        let what = if cfg!(target_os = "linux") {
            "KVM"
        } else {
            "NVMM"
        };
        eprintln!("kire: warning: no hardware virtualization enabled ({what}); the VM runs under TCG and will be slow");
    }
    let debug = std::env::var_os("KIRE_VM_DEBUG").is_some();

    let logs = launch.work_dir.join("logs");
    fs::create_dir_all(&logs)?;
    let vm_log = logs.join("vm.log");
    File::create(&vm_log)?;
    let qemu_log = logs.join("qemu.log");
    let config_raw = launch.work_dir.join("config.raw");
    fs::write(&config_raw, vm::config_block(&launch.config))?;

    let _ = fs::remove_dir_all(&launch.run_dir);
    fs::create_dir_all(&launch.run_dir)?;
    let sock = |name: &str| launch.run_dir.join(format!("{name}.sock"));
    if sock("stderr").as_os_str().len() > 100 {
        bail!(
            "socket path too long ({}); use a shorter --root",
            sock("stderr").display()
        );
    }
    let mut listeners = Vec::new();
    for name in vm::CHANNELS {
        let listener = UnixListener::bind(sock(name))
            .with_context(|| format!("listening on {}", sock(name).display()))?;
        listener.set_nonblocking(true)?;
        listeners.push(listener);
    }

    let mut drives = vec![
        launch.vda.clone(),
        Drive {
            path: config_raw,
            format: "raw",
            readonly: true,
        },
    ];
    drives.extend(launch.extra.iter().cloned());
    let spec = vm::VmSpec {
        arch: launch.arch,
        accel,
        memory_mb: launch.memory_mb,
        cpus: launch.cpus,
        kernel: kit.kernel.clone(),
        initramfs: kit.initramfs.clone(),
        drives,
        shares: launch.shares.clone(),
        sock_dir: launch.run_dir.clone(),
        console_log: vm_log.clone(),
        ports: launch.ports.clone(),
        debug,
    };
    let args = vm::qemu_args(&spec)?;
    util::debug(format!("vm: {} {}", qemu.display(), args.join(" ")));

    let mut command = Command::new(&qemu);
    command.args(&args).stdin(Stdio::null());
    if debug {
        use std::os::fd::AsFd;
        command.stdout(Stdio::from(std::io::stderr().as_fd().try_clone_to_owned()?));
        command.stderr(Stdio::inherit());
    } else {
        let log = File::create(&qemu_log)?;
        command.stdout(Stdio::from(log.try_clone()?));
        command.stderr(Stdio::from(log));
    }
    if !matches!(relay, Relay::Quiet) {
        // Own process group: the terminal's ^C goes to kire, which forwards
        // it to the command. (Unpack VMs just die with kire.)
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
    let mut child = QemuChild(Some(
        command
            .spawn()
            .with_context(|| format!("starting {}", qemu.display()))?,
    ));
    let qemu_pid = child.id();

    // QEMU connects to every channel while it starts up.
    let mut streams = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    for (listener, name) in listeners.iter().zip(vm::CHANNELS) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    streams.push(stream);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.try_wait()? {
                        bail!("QEMU failed to start ({status}){}", log_tail(&qemu_log, 15));
                    }
                    if Instant::now() > deadline {
                        bail!("QEMU did not connect the {name} channel");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    drop(listeners);
    for name in vm::CHANNELS {
        let _ = fs::remove_file(sock(name));
    }
    let stdin_sock = streams.pop().unwrap();
    let stderr_sock = streams.pop().unwrap();
    let stdout_sock = streams.pop().unwrap();
    let ctl_sock = streams.pop().unwrap();

    let ctl_writer = Ctl::new(ctl_sock.try_clone()?);
    let execs: SharedExecs = Arc::default();

    // Clients of `kire exec` and `kire stop`: listening before the state
    // says "running", so they always find the socket. What they send waits
    // in Ctl until the guest is ready.
    let api_path = launch.run_dir.join("api.sock");
    if !matches!(relay, Relay::Quiet) {
        let listener = UnixListener::bind(&api_path)?;
        let ctl = ctl_writer.clone();
        let execs = execs.clone();
        std::thread::spawn(move || serve_api(listener, ctl, execs));
    }

    on_started(qemu_pid)?;

    // Output relays.
    let sinks = Sinks::new(&relay)?;
    let out_thread = {
        let sink = sinks.stdout.clone();
        std::thread::spawn(move || copy_to_sink(stdout_sock, &sink))
    };
    let err_thread = {
        let sink = sinks.stderr.clone();
        std::thread::spawn(move || copy_to_sink(stderr_sock, &sink))
    };

    // ctl reader.
    let ctl_thread = {
        let tracker = tracker.clone();
        let execs = execs.clone();
        let vm_log = vm_log.clone();
        let ctl = ctl_writer.clone();
        std::thread::spawn(move || read_ctl(ctl_sock, &ctl, &tracker, &execs, &vm_log))
    };

    // Keep vm.log (kernel console and init's log lines) bounded.
    let vm_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let vm_running = vm_running.clone();
        let vm_log = vm_log.clone();
        std::thread::spawn(move || {
            while vm_running.load(Ordering::Relaxed) {
                let _ = trim_log(&vm_log, VM_LOG_MAX, VM_LOG_KEEP);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }

    // stdin and signals.
    let (interactive, tty, forward) = match &relay {
        Relay::Terminal { interactive, tty } => (*interactive, *tty, true),
        Relay::Log(_) => (false, false, true),
        Relay::Quiet => (false, false, false),
    };
    let raw = if tty && interactive {
        RawMode::enable()
    } else {
        None
    };
    // The stdin socket stays open until QEMU exits: closing it makes QEMU
    // drop data it has not handed to the guest yet.
    let _stdin_keep = if interactive {
        let ctl = ctl_writer.clone();
        let mut sock = stdin_sock.try_clone()?;
        let tracker = tracker.clone();
        std::thread::spawn(move || {
            // Like ctl writes, stdin waits for the guest's ports to be open
            // (QEMU holds earlier bytes only while our socket stays open).
            while !tracker.lock().unwrap().ready {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 16 * 1024];
            // The guest learns where stdin ends from the byte count: the
            // ctl message can overtake data still queued in the stdin port.
            let mut total: u64 = 0;
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if sock.write_all(&buf[..n]).is_err() {
                            return;
                        }
                        total += n as u64;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = send_ctl(&ctl, &json!({"t": "stdin_eof", "bytes": total}));
        });
        stdin_sock
    } else {
        // Detached -i: stdin never ends, like `docker run -di`.
        stdin_sock
    };
    let signals = if forward {
        let ctl = ctl_writer.clone();
        let qemu_pid = qemu_pid as i32;
        let mut interrupts = 0;
        Some(SignalForwarder::install(move |sig| {
            if sig == libc::SIGINT {
                // A third ^C gives up on the guest.
                interrupts += 1;
                if interrupts >= 3 {
                    eprintln!("kire: killing the VM");
                    let _ = util::signal_pid(qemu_pid, libc::SIGKILL);
                    return;
                }
            }
            let msg = if sig == libc::SIGWINCH {
                if !tty {
                    return;
                }
                let Some((rows, cols)) = terminal_size() else {
                    return;
                };
                json!({"t": "resize", "rows": rows, "cols": cols})
            } else {
                json!({"t": "signal", "sig": sig})
            };
            let _ = send_ctl(&ctl, &msg);
        })?)
    } else {
        // Unpack VMs: ^C stops the VM, so the caller can clean up its
        // unfinished disk instead of dying with it.
        let qemu_pid = qemu_pid as i32;
        Some(SignalForwarder::install(move |sig| {
            if sig != libc::SIGWINCH {
                INTERRUPTED.store(true, Ordering::Relaxed);
                let _ = util::signal_pid(qemu_pid, libc::SIGKILL);
            }
        })?)
    };

    let status = child.wait()?;
    util::debug(format!("vm: QEMU exited ({status})"));
    vm_running.store(false, Ordering::Relaxed);
    let _ = ctl_thread.join();
    // Clients still waiting for their exec get an end, not a hang.
    execs.lock().unwrap().close();
    let _ = out_thread.join();
    let _ = err_thread.join();
    drop(signals);
    drop(raw);
    let _ = fs::remove_file(&api_path);
    let _ = fs::remove_dir_all(&launch.run_dir);

    let outcome = tracker.lock().unwrap().outcome.clone();
    Ok(match outcome {
        Some(outcome) => outcome,
        None if tracker.lock().unwrap().done => Outcome::Done,
        None => Outcome::NoResult(log_tail(&vm_log, 20)),
    })
}

/// Set when ^C stopped an unpack VM.
static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// QEMU, killed if we return early (an error after it started).
struct QemuChild(Option<std::process::Child>);

impl QemuChild {
    fn id(&self) -> u32 {
        self.0.as_ref().map(|c| c.id()).unwrap_or(0)
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.0.as_mut().map(|c| c.try_wait()).transpose()?.flatten();
        if status.is_some() {
            self.0 = None;
        }
        Ok(status)
    }

    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.0.as_mut().expect("QEMU already reaped").wait()?;
        self.0 = None;
        Ok(status)
    }
}

impl Drop for QemuChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// vm.log is cut back to its last VM_LOG_KEEP bytes when it grows past
/// VM_LOG_MAX.
const VM_LOG_MAX: u64 = 8 << 20;
const VM_LOG_KEEP: u64 = 1 << 20;

fn trim_log(path: &Path, max: u64, keep: u64) -> std::io::Result<bool> {
    let len = fs::metadata(path)?.len();
    if len <= max {
        return Ok(false);
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    file.seek(SeekFrom::Start(len.saturating_sub(keep)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let start = tail.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    file.set_len(0)?;
    // QEMU appends too: write through an append handle so neither side
    // overwrites the other.
    let mut append = OpenOptions::new().append(true).open(path)?;
    writeln!(append, "[kire: earlier lines of this log were dropped]")?;
    append.write_all(&tail[start..])?;
    Ok(true)
}

fn log_tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    if all.is_empty() {
        return String::new();
    }
    let start = all.len().saturating_sub(lines);
    format!(
        "; last lines of {}:\n{}",
        path.display(),
        all[start..].join("\n")
    )
}

fn send_line(stream: &Arc<Mutex<UnixStream>>, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    stream.lock().unwrap().write_all(line.as_bytes())
}

/// Most bytes of ctl messages held back until the guest is ready.
const CTL_PENDING_MAX: usize = 16 << 20;

/// The host end of kire.ctl. Messages wait until the guest has sent
/// `ready` (it has opened its ports): QEMU holds bytes for a port the guest
/// has not opened only while our socket stays open, so we don't lean on it.
struct Ctl {
    stream: UnixStream,
    ready: bool,
    pending: Vec<u8>,
}

type SharedCtl = Arc<Mutex<Ctl>>;

impl Ctl {
    fn new(stream: UnixStream) -> SharedCtl {
        Arc::new(Mutex::new(Ctl {
            stream,
            ready: false,
            pending: Vec::new(),
        }))
    }
}

fn send_ctl(ctl: &SharedCtl, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut ctl = ctl.lock().unwrap();
    if ctl.ready {
        return ctl.stream.write_all(line.as_bytes());
    }
    if ctl.pending.len() + line.len() > CTL_PENDING_MAX {
        return Err(std::io::Error::other("the VM is not ready"));
    }
    ctl.pending.extend_from_slice(line.as_bytes());
    Ok(())
}

/// The guest is ready: send what waited.
fn ctl_ready(ctl: &SharedCtl) {
    let mut ctl = ctl.lock().unwrap();
    if !ctl.ready {
        let pending = std::mem::take(&mut ctl.pending);
        let _ = ctl.stream.write_all(&pending);
        ctl.ready = true;
    }
}

/// Longest line read from the guest's ctl port, an api client or the
/// supervisor; longer ones are skipped.
const MAX_LINE: usize = 1 << 20;

/// Read one line into `buf` (without the newline). Ok(None) at the end;
/// Ok(Some(false)) for a line longer than `max`, which is skipped whole.
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut too_long = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok((too_long || !buf.is_empty()).then_some(!too_long));
        }
        let (chunk, used, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..i], i + 1, true),
            None => (available, available.len(), false),
        };
        if !too_long {
            if buf.len() + chunk.len() > max {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(used);
        if done {
            return Ok(Some(!too_long));
        }
    }
}

/// Output bytes queued for one exec client before it counts as stuck (a
/// paused `kire exec c cat big | less`). A stuck client is disconnected
/// rather than stalling the ctl channel for everyone.
const EXEC_QUEUE_BYTES: usize = 16 << 20;

struct ExecClient {
    queue: std::sync::mpsc::Sender<String>,
    /// Bytes in `queue` not written to the client yet.
    queued: Arc<std::sync::atomic::AtomicUsize>,
    stream: UnixStream,
}

impl ExecClient {
    /// Queue a line; false if the client already has too much unread.
    fn push(&self, line: String) -> bool {
        let len = line.len();
        if self.queued.load(Ordering::Relaxed) + len > EXEC_QUEUE_BYTES {
            return false;
        }
        self.queued.fetch_add(len, Ordering::Relaxed);
        // A closed queue: the client's writer is gone; its api thread
        // cleans up.
        let _ = self.queue.send(line);
        true
    }
}

/// The `kire exec` clients of a VM, by exec id.
#[derive(Default)]
struct Execs {
    /// QEMU exited: no new clients.
    closed: bool,
    clients: HashMap<String, ExecClient>,
}

type SharedExecs = Arc<Mutex<Execs>>;

impl Execs {
    /// Register a client, with a thread that writes its messages. False once
    /// the VM is gone.
    fn add(&mut self, id: &str, stream: &UnixStream) -> bool {
        if self.closed {
            return false;
        }
        let (Ok(mut out), Ok(handle)) = (stream.try_clone(), stream.try_clone()) else {
            return false;
        };
        let (queue, lines) = std::sync::mpsc::channel::<String>();
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let written = queued.clone();
        std::thread::spawn(move || {
            for line in lines {
                if out.write_all(line.as_bytes()).is_err() {
                    break;
                }
                written.fetch_sub(line.len(), Ordering::Relaxed);
            }
        });
        self.clients.insert(
            id.to_string(),
            ExecClient {
                queue,
                queued,
                stream: handle,
            },
        );
        true
    }

    /// The VM is gone: hang up on every client.
    fn close(&mut self) {
        self.closed = true;
        for (_, client) in self.clients.drain() {
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn read_ctl(
    sock: UnixStream,
    ctl: &SharedCtl,
    tracker: &Mutex<Tracker>,
    execs: &Mutex<Execs>,
    vm_log: &Path,
) {
    let mut reader = BufReader::new(sock);
    let mut buf = Vec::new();
    while let Ok(Some(complete)) = read_line_capped(&mut reader, &mut buf, MAX_LINE) {
        if !complete {
            util::debug("vm: ctl line too long, skipped");
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            util::debug(format!("vm: bad ctl line: {line}"));
            continue;
        };
        let kind = msg.get("t").and_then(Value::as_str).unwrap_or("");
        if let Some(id) = msg.get("id").and_then(Value::as_str) {
            let mut execs = execs.lock().unwrap();
            let mut stuck = false;
            if let Some(client) = execs.clients.get(id) {
                let mut forwarded = msg.clone();
                if let Some(obj) = forwarded.as_object_mut() {
                    obj.remove("id");
                }
                // Never block here: the client's own thread does the writing.
                if !client.push(format!("{forwarded}\n")) {
                    stuck = true;
                    // Its api thread sees the hang-up and sends the process SIGHUP.
                    let _ = client.stream.shutdown(std::net::Shutdown::Both);
                    eprintln!("kire: exec {id} does not read its output; disconnected it");
                }
            }
            if (kind == "exec_exit" || kind == "error") && !stuck {
                execs.clients.remove(id);
            }
            continue;
        }
        util::debug(format!("vm: ctl {line}"));
        let mut t = tracker.lock().unwrap();
        match kind {
            "exit" => {
                let code = msg.get("code").and_then(Value::as_i64).unwrap_or(1) as i32;
                t.outcome = Some(Outcome::Exit(code));
            }
            "error" => {
                t.outcome = Some(Outcome::Error {
                    kind: msg
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("other")
                        .into(),
                    msg: msg
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .into(),
                });
            }
            "ready" => {
                ctl_ready(ctl);
                t.ready = true;
            }
            "done" => {
                t.done = true;
                if t.outcome.is_none() {
                    t.outcome = Some(Outcome::Done);
                }
            }
            "log" => {
                let text = msg.get("msg").and_then(Value::as_str).unwrap_or("");
                if let Ok(mut file) = OpenOptions::new().append(true).open(vm_log) {
                    let _ = writeln!(file, "init: {text}");
                }
            }
            _ => {}
        }
    }
}

/// One line-JSON client per connection: `{"t":"exec",...}` then
/// exec_stdin/exec_stdin_eof/exec_signal, or a single `{"t":"signal"}`.
fn serve_api(listener: UnixListener, ctl: SharedCtl, execs: SharedExecs) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    for client in listener.incoming() {
        let Ok(client) = client else { continue };
        let ctl = ctl.clone();
        let execs = execs.clone();
        std::thread::spawn(move || {
            let Ok(mut writer) = client.try_clone() else {
                return;
            };
            let mut id: Option<String> = None;
            let mut reader = BufReader::new(client);
            let mut buf = Vec::new();
            while let Ok(Some(complete)) = read_line_capped(&mut reader, &mut buf, MAX_LINE) {
                if !complete {
                    continue;
                }
                let Ok(mut msg) = serde_json::from_slice::<Value>(&buf) else {
                    continue;
                };
                let kind = msg
                    .get("t")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match kind.as_str() {
                    "signal" => {
                        let _ = send_ctl(&ctl, &msg);
                    }
                    "exec" if id.is_none() => {
                        let new_id = format!("e{}", NEXT.fetch_add(1, Ordering::Relaxed));
                        let added = execs.lock().unwrap().add(&new_id, &writer);
                        msg["id"] = json!(new_id);
                        if !added || send_ctl(&ctl, &msg).is_err() {
                            execs.lock().unwrap().clients.remove(&new_id);
                            let reply =
                                json!({"t": "error", "msg": "the container is not running"});
                            let _ = writeln!(writer, "{reply}");
                            return;
                        }
                        id = Some(new_id);
                    }
                    "exec_stdin" | "exec_stdin_eof" | "exec_signal" => {
                        if let Some(id) = &id {
                            msg["id"] = json!(id);
                            let _ = send_ctl(&ctl, &msg);
                        }
                    }
                    _ => {}
                }
            }
            // Client went away (or was hung up on): stop its process if it
            // is still running.
            if let Some(id) = id {
                let mut execs = execs.lock().unwrap();
                if !execs.closed && execs.clients.remove(&id).is_some() {
                    drop(execs);
                    let _ = send_ctl(
                        &ctl,
                        &json!({"t": "exec_signal", "id": id, "sig": libc::SIGHUP}),
                    );
                }
            }
        });
    }
}

#[derive(Clone)]
enum Sink {
    Stdout,
    Stderr,
    File(Arc<Mutex<File>>),
    Discard,
}

struct Sinks {
    stdout: Sink,
    stderr: Sink,
}

impl Sinks {
    fn new(relay: &Relay) -> Result<Sinks> {
        Ok(match relay {
            Relay::Terminal { .. } => Sinks {
                stdout: Sink::Stdout,
                stderr: Sink::Stderr,
            },
            Relay::Log(path) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let file = OpenOptions::new().create(true).append(true).open(path)?;
                let file = Arc::new(Mutex::new(file));
                Sinks {
                    stdout: Sink::File(file.clone()),
                    stderr: Sink::File(file),
                }
            }
            Relay::Quiet => {
                let sink = if std::env::var_os("KIRE_VM_DEBUG").is_some() {
                    Sink::Stderr
                } else {
                    Sink::Discard
                };
                Sinks {
                    stdout: sink.clone(),
                    stderr: sink,
                }
            }
        })
    }
}

fn copy_to_sink(mut sock: UnixStream, sink: &Sink) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match sock.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let data = &buf[..n];
        let _ = match sink {
            Sink::Stdout => {
                let mut out = std::io::stdout().lock();
                out.write_all(data).and_then(|_| out.flush())
            }
            Sink::Stderr => {
                let mut err = std::io::stderr().lock();
                err.write_all(data).and_then(|_| err.flush())
            }
            Sink::File(file) => {
                let mut file = file.lock().unwrap();
                file.seek(SeekFrom::End(0))
                    .and_then(|_| file.write_all(data))
            }
            Sink::Discard => Ok(()),
        };
    }
}

// ======================================================================
// terminal and signals
// ======================================================================

fn terminal_size() -> Option<(u16, u16)> {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, &mut size) } == 0 && size.ws_row > 0 {
            return Some((size.ws_row, size.ws_col));
        }
    }
    None
}

/// Puts stdin in raw mode while alive.
struct RawMode(libc::termios);

impl RawMode {
    fn enable() -> Option<RawMode> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let fd = libc::STDIN_FILENO;
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
            return None;
        }
        let saved = term;
        term.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        term.c_oflag &= !libc::OPOST;
        term.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        term.c_cflag &= !(libc::CSIZE | libc::PARENB);
        term.c_cflag |= libc::CS8;
        term.c_cc[libc::VMIN] = 1;
        term.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
        Some(RawMode(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);
const FORWARDED_SIGNALS: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGWINCH];

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = sig as u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
    }
}

/// Calls `handler` (on a thread) for SIGINT, SIGTERM, SIGHUP and SIGWINCH
/// until dropped; then the default dispositions come back.
struct SignalForwarder;

impl SignalForwarder {
    fn install(mut handler: impl FnMut(libc::c_int) + Send + 'static) -> Result<SignalForwarder> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        SIGNAL_PIPE.store(fds[1], Ordering::Relaxed);
        for sig in FORWARDED_SIGNALS {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        }
        let read_fd = fds[0];
        std::thread::spawn(move || {
            let mut byte = 0u8;
            loop {
                let n =
                    unsafe { libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    if byte == 0 {
                        break;
                    }
                    handler(byte as libc::c_int);
                } else if n == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
            unsafe { libc::close(read_fd) };
        });
        Ok(SignalForwarder)
    }
}

impl Drop for SignalForwarder {
    fn drop(&mut self) {
        for sig in FORWARDED_SIGNALS {
            unsafe { libc::signal(sig, libc::SIG_DFL) };
        }
        let fd = SIGNAL_PIPE.swap(-1, Ordering::Relaxed);
        if fd >= 0 {
            let stop = 0u8;
            unsafe {
                libc::write(fd, &stop as *const u8 as *const libc::c_void, 1);
                libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_ctl() -> SharedCtl {
        let (ours, theirs) = UnixStream::pair().unwrap();
        std::mem::forget(theirs);
        Ctl::new(ours)
    }

    #[test]
    fn ctl_writes_wait_for_ready() {
        let (ours, mut guest_port) = UnixStream::pair().unwrap();
        let ctl = Ctl::new(ours);
        send_ctl(&ctl, &json!({"t": "signal", "sig": 15})).unwrap();
        guest_port.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 256];
        assert!(guest_port.read(&mut buf).is_err(), "nothing before ready");
        // The guest says ready on its ctl port: the queued message goes out,
        // later ones go straight through.
        let (mut guest_ctl, host_ctl) = UnixStream::pair().unwrap();
        writeln!(guest_ctl, r#"{{"t":"ready"}}"#).unwrap();
        drop(guest_ctl);
        let tracker = Mutex::new(Tracker::default());
        read_ctl(
            host_ctl,
            &ctl,
            &tracker,
            &Mutex::new(Execs::default()),
            Path::new("/nonexistent"),
        );
        assert!(tracker.lock().unwrap().ready);
        send_ctl(&ctl, &json!({"t": "signal", "sig": 2})).unwrap();
        guest_port.set_nonblocking(false).unwrap();
        guest_port
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(guest_port);
        let mut lines = String::new();
        reader.read_line(&mut lines).unwrap();
        reader.read_line(&mut lines).unwrap();
        assert_eq!(
            lines,
            "{\"sig\":15,\"t\":\"signal\"}\n{\"sig\":2,\"t\":\"signal\"}\n"
        );
        // Before ready, a flood is refused rather than buffered without end.
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let early = Ctl::new(ours);
        let big = json!({"t": "exec_stdin", "data": "x".repeat(1 << 20)});
        let sent = (0..40)
            .take_while(|_| send_ctl(&early, &big).is_ok())
            .count();
        assert!(sent < 17, "{sent}");
    }

    #[test]
    fn ctl_messages_set_outcome_and_route_exec_output() {
        let (guest, host) = UnixStream::pair().unwrap();
        let (client_host, mut client) = UnixStream::pair().unwrap();
        let tracker = Mutex::new(Tracker::default());
        let execs = Mutex::new(Execs::default());
        assert!(execs.lock().unwrap().add("e1", &client_host));
        let log = std::env::temp_dir().join(format!("kire-vmlog-{}", util::random_hex(4)));
        File::create(&log).unwrap();
        {
            let mut guest = guest;
            writeln!(guest, r#"{{"t":"ready"}}"#).unwrap();
            writeln!(guest, r#"{{"t":"log","msg":"hello"}}"#).unwrap();
            writeln!(
                guest,
                r#"{{"t":"exec_out","id":"e1","fd":1,"data":"aGk="}}"#
            )
            .unwrap();
            writeln!(guest, r#"{{"t":"exec_exit","id":"e1","code":3}}"#).unwrap();
            writeln!(guest, r#"{{"t":"exit","code":7}}"#).unwrap();
        }
        read_ctl(host, &dummy_ctl(), &tracker, &execs, &log);
        assert_eq!(tracker.lock().unwrap().outcome, Some(Outcome::Exit(7)));
        assert!(execs.lock().unwrap().clients.is_empty());
        assert_eq!(fs::read_to_string(&log).unwrap(), "init: hello\n");
        let mut got = String::new();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut reader = BufReader::new(&mut client);
        reader.read_line(&mut got).unwrap();
        assert_eq!(got.trim(), r#"{"data":"aGk=","fd":1,"t":"exec_out"}"#);
        let _ = fs::remove_file(log);
    }

    #[test]
    fn error_message_outcome() {
        let (mut guest, host) = UnixStream::pair().unwrap();
        writeln!(
            guest,
            r#"{{"t":"error","kind":"notfound","msg":"nope: not found"}}"#
        )
        .unwrap();
        drop(guest);
        let tracker = Mutex::new(Tracker::default());
        read_ctl(
            host,
            &dummy_ctl(),
            &tracker,
            &Mutex::new(Execs::default()),
            Path::new("/nonexistent"),
        );
        assert_eq!(
            tracker.lock().unwrap().outcome,
            Some(Outcome::Error {
                kind: "notfound".into(),
                msg: "nope: not found".into()
            })
        );
    }

    #[test]
    fn long_lines_are_skipped_not_buffered() {
        let mut data = b"short\n".to_vec();
        data.extend(std::iter::repeat(b'x').take(100));
        data.extend_from_slice(b"\nnext\ntail");
        let mut reader = BufReader::with_capacity(16, &data[..]);
        let mut buf = Vec::new();
        let mut got = Vec::new();
        while let Some(ok) = read_line_capped(&mut reader, &mut buf, 50).unwrap() {
            got.push((ok, String::from_utf8(buf.clone()).unwrap()));
        }
        assert_eq!(
            got,
            vec![
                (true, "short".to_string()),
                (false, String::new()),
                (true, "next".to_string()),
                (true, "tail".to_string()),
            ]
        );
    }

    #[test]
    fn a_stuck_exec_client_does_not_stall_ctl() {
        let (guest, host) = UnixStream::pair().unwrap();
        // A client that never reads.
        let (stuck_host, _stuck_client) = UnixStream::pair().unwrap();
        let (ok_host, mut ok_client) = UnixStream::pair().unwrap();
        let execs = Mutex::new(Execs::default());
        assert!(execs.lock().unwrap().add("e1", &stuck_host));
        assert!(execs.lock().unwrap().add("e2", &ok_host));
        let tracker = Mutex::new(Tracker::default());
        let writer = std::thread::spawn(move || {
            let mut guest = guest;
            let chunk = "A".repeat(20000);
            for _ in 0..(EXEC_QUEUE_BYTES / 20000 + 200) {
                let line = format!(r#"{{"t":"exec_out","id":"e1","fd":1,"data":"{chunk}"}}"#);
                writeln!(guest, "{line}").unwrap();
            }
            writeln!(guest, r#"{{"t":"exec_exit","id":"e2","code":0}}"#).unwrap();
            writeln!(guest, r#"{{"t":"exit","code":0}}"#).unwrap();
        });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let log = std::env::temp_dir().join(format!("kire-vmlog-{}", util::random_hex(4)));
        std::thread::spawn(move || {
            read_ctl(host, &dummy_ctl(), &tracker, &execs, &log);
            let _ = done_tx.send(tracker.lock().unwrap().outcome.clone());
        });
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("ctl reader stalled on a client that does not read");
        assert_eq!(outcome, Some(Outcome::Exit(0)));
        writer.join().unwrap();
        let mut line = String::new();
        ok_client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        BufReader::new(&mut ok_client).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), r#"{"code":0,"t":"exec_exit"}"#);
    }

    #[test]
    fn closed_execs_hang_up_and_refuse_clients() {
        let (host_side, mut client) = UnixStream::pair().unwrap();
        let mut execs = Execs::default();
        assert!(execs.add("e1", &host_side));
        execs.close();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut rest = Vec::new();
        assert_eq!(client.read_to_end(&mut rest).unwrap(), 0);
        let (other, _keep) = UnixStream::pair().unwrap();
        assert!(!execs.add("e2", &other));
    }

    #[test]
    fn vm_log_is_trimmed_to_its_tail() {
        let log = std::env::temp_dir().join(format!("kire-vmlog-{}", util::random_hex(4)));
        let mut text = String::new();
        for i in 0..2000 {
            text.push_str(&format!("line {i}\n"));
        }
        fs::write(&log, &text).unwrap();
        assert!(!trim_log(&log, 1 << 20, 100).unwrap());
        assert!(trim_log(&log, 1000, 100).unwrap());
        let after = fs::read_to_string(&log).unwrap();
        assert!(after.starts_with("[kire: earlier lines"));
        assert!(after.ends_with("line 1999\n"));
        assert!(after.len() < 200, "{after}");
        assert!(after.lines().skip(1).all(|l| l.starts_with("line ")));
        let _ = fs::remove_file(log);
    }

    #[test]
    fn disk_uuid_from_digest() {
        assert_eq!(
            disk_uuid("sha256:c64c687cbea9300178b30c95835354e34c4e4febc4badfe27102879de0483b5e")
                .as_deref(),
            Some("c64c687c-bea9-8001-b8b3-0c95835354e3")
        );
        assert_eq!(disk_uuid("sha256:abc"), None);
    }

    #[test]
    fn run_lock_is_exclusive_and_handed_over() {
        let dir = std::env::temp_dir().join(format!("kire-runlock-{}", util::random_hex(4)));
        fs::create_dir_all(&dir).unwrap();
        let lock = claim_container(&dir, "c").unwrap();
        let err = claim_container(&dir, "c").err().unwrap();
        assert!(format!("{err}").contains("still shutting down"));
        // Handover: the descriptor is adopted (same file), the lock stays.
        begin_lock_handover(&lock);
        let fd: i32 = std::env::var(RUN_LOCK_FD_ENV).unwrap().parse().unwrap();
        let dup = unsafe { libc::dup(fd) };
        std::env::set_var(RUN_LOCK_FD_ENV, dup.to_string());
        let adopted = inherited_lock(&dir).expect("adopt the lock");
        end_lock_handover();
        drop(lock);
        assert!(
            matches!(lock_container(&dir).unwrap(), vm::TryLock::Busy),
            "the adopted copy holds it"
        );
        drop(adopted);
        assert!(matches!(
            lock_container(&dir).unwrap(),
            vm::TryLock::Locked(_)
        ));
        // A descriptor of some other file is not taken.
        let other = File::open("/dev/null").unwrap();
        use std::os::fd::AsRawFd;
        std::env::set_var(RUN_LOCK_FD_ENV, other.as_raw_fd().to_string());
        assert!(inherited_lock(&dir).is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
